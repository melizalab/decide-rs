//! Finds a box's hardware for `decide-config` (#67): the board on the cape and which
//! connector it is on, a bare rangefinder, and the sound card. Run it with
//! decide-core stopped, which otherwise holds the interrupt lines and the I²C bus.
//!
//! The board is a PCF8575 expander on i2c-1, and its type comes from lines 5 and 9
//! (see `../finchboard` for the board designs):
//! - the revised finchboard straps both to ground (JP4, JP3);
//! - on a peckboard, line 9 is an IR emitter: turning it off breaks a beam, so the
//!   expander's interrupt falls on the connector's line, 22-25 on gpiochip2;
//! - a later finchboard may switch its emitters with lines 5 and 9, so both fire;
//! - on a prototype finchboard both float, and neither fires.
//!
//! A finchboard's connector is found by asking for a beam to be broken.

use gpio_cdev::{Chip, EventRequestFlags, LineEventHandle, LineRequestFlags};
use i2cdev::core::I2CDevice;
use i2cdev::linux::LinuxI2CDevice;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::setup::{Board, Rangefinder};

/// The bus the cape's connectors are on.
const CAPE_BUS: u32 = 1;
/// The expander's possible addresses (AD0 and AD1 are set by jumpers).
const EXPANDER_ADDRESSES: std::ops::RangeInclusive<u16> = 0x20..=0x23;
/// The cape connectors' interrupt lines.
const INTERRUPT_CHIP: &str = "/dev/gpiochip2";
const INTERRUPT_LINES: [u32; 4] = [22, 23, 24, 25];
/// Expander lines: the version straps or emitter lines, and a beam (an input on
/// every board), read to clear the interrupt.
const LINE_5: u32 = 5;
const LINE_9: u32 = 9;
const BEAM_LINE: u32 = 15;
/// How long a peck may take.
const PECK_WAIT: Duration = Duration::from_secs(30);
const CONSUMER: &str = "decide-config";

/// The kind of board, finer than `Board`, from what lines 5 and 9 do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    Peckboard,
    /// The revised finchboard, with lines 5 and 9 strapped to ground.
    Finchboard2,
    /// A finchboard whose emitters are switched by lines 5 and 9.
    Finchboard3,
    /// Nothing responded: a prototype finchboard, or a peckboard whose emitters
    /// don't work; asked.
    Unresponsive,
}

/// Identifies the board from lines 5 and 9: whether both read low, and whether
/// pulsing each low made the interrupt fall.
pub fn identify(straps_low: bool, line_9_fires: bool, line_5_fires: bool) -> Identity {
    match (straps_low, line_9_fires, line_5_fires) {
        (true, _, _) => Identity::Finchboard2,
        (false, true, true) => Identity::Finchboard3,
        (false, true, false) => Identity::Peckboard,
        (false, false, _) => Identity::Unresponsive,
    }
}

/// What detection found. `None` means it couldn't tell, so the current file's value
/// is kept; `Some(None)` means it found that there is none.
#[derive(Debug, Default)]
pub struct Detected {
    pub board: Option<Option<Board>>,
    pub interrupt_offset: Option<u32>,
    pub device_chip: Option<String>,
    pub rangefinder: Option<Option<Rangefinder>>,
    pub i2c_bus: Option<String>,
    pub sound: Option<bool>,
}

/// How detection talks to the user: `say` reports progress, `ask` asks a yes/no
/// question with a default.
pub trait Prompt {
    fn say(&mut self, message: &str);
    fn ask(&mut self, question: &str, default: bool) -> bool;
}

/// Finds the hardware. `board` and `interrupt` are what the user already gave;
/// detection doesn't look for those.
pub fn detect(
    prompt: &mut dyn Prompt,
    board: Option<Option<Board>>,
    interrupt: Option<u32>,
) -> anyhow::Result<Detected> {
    if let Some(pid) = running_controller() {
        anyhow::bail!(
            "decide-core is running (pid {}); stop it first, or use --no-detect",
            pid
        );
    }
    let mut found = Detected::default();
    match find_expander(prompt) {
        Expander::Found { address, chip } => {
            prompt.say(&format!(
                "PCF8575 expander at 0x{:02x} on i2c-{}: {}",
                address,
                CAPE_BUS,
                chip.display()
            ));
            found.device_chip = Some(chip.display().to_string());
            let (identified, line) = find_board(prompt, &chip, board, interrupt)?;
            found.board = Some(Some(identified));
            found.interrupt_offset = line;
            // a board brings its own rangefinder, or none
            found.rangefinder = Some(None);
        }
        Expander::Absent => {
            prompt.say(&format!("no board: no PCF8575 on i2c-{}", CAPE_BUS));
            found.board = Some(None);
            let (rangefinder, bus) = find_rangefinder(prompt);
            found.rangefinder = rangefinder;
            found.i2c_bus = bus;
        }
        Expander::Unknown => {}
    }
    // /proc/asound exists wherever ALSA does; without it, don't guess
    if Path::new("/proc/asound").exists() {
        let card = Path::new("/proc/asound/card1").exists();
        if !card {
            prompt.say("no sound card 1 (hw:1): leaving out sound playback; run decide-config again after plugging in the USB sound card");
        }
        found.sound = Some(card);
    }
    Ok(found)
}

/// The pid of a running decide-core, if any.
fn running_controller() -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let comm = std::fs::read_to_string(entry.path().join("comm")).ok()?;
            comm.trim().starts_with("decide-core").then_some(pid)
        })
}

enum Expander {
    Found {
        address: u16,
        chip: PathBuf,
    },
    Absent,
    /// There may be one, but it can't be used: not registered, or the bus can't be
    /// read.
    Unknown,
}

fn find_expander(prompt: &mut dyn Prompt) -> Expander {
    for address in EXPANDER_ADDRESSES.clone() {
        if let Some(chip) = registered_expander(address) {
            return Expander::Found { address, chip };
        }
    }
    let bus = format!("/dev/i2c-{}", CAPE_BUS);
    if !Path::new(&bus).exists() {
        prompt.say(&format!("{} doesn't exist; not looking for a board", bus));
        return Expander::Unknown;
    }
    let Some(address) = EXPANDER_ADDRESSES
        .clone()
        .find(|&a| answers(&bus, a) == Some(true))
    else {
        return Expander::Absent;
    };
    let register = format!("/sys/bus/i2c/devices/i2c-{}/new_device", CAPE_BUS);
    let command = format!("pcf8575 0x{:02x}", address);
    prompt.say(&format!(
        "a PCF8575 answers at 0x{:02x}, but isn't registered with the kernel",
        address
    ));
    if !nix::unistd::geteuid().is_root() {
        prompt.say(&format!(
            "register it with: echo {} | sudo tee {}; then run decide-config again",
            command, register
        ));
        return Expander::Unknown;
    }
    if !prompt.ask(&format!("Register it ({} > {})?", command, register), true) {
        return Expander::Unknown;
    }
    if let Err(e) = std::fs::write(&register, &command) {
        prompt.say(&format!("could not register it: {}", e));
        return Expander::Unknown;
    }
    std::thread::sleep(Duration::from_millis(500));
    match registered_expander(address) {
        Some(chip) => Expander::Found { address, chip },
        None => {
            prompt.say("registered, but no gpiochip appeared");
            Expander::Unknown
        }
    }
}

/// The gpiochip of a PCF8575 registered at `address` on the cape's bus.
fn registered_expander(address: u16) -> Option<PathBuf> {
    let device = format!("{}-{:04x}", CAPE_BUS, address);
    let name = std::fs::read_to_string(format!("/sys/bus/i2c/devices/{}/name", device)).ok()?;
    if name.trim() != "pcf8575" {
        return None;
    }
    std::fs::read_dir("/sys/bus/gpio/devices")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let real = std::fs::canonicalize(entry.path()).ok()?;
            real.to_str()?
                .contains(&format!("/{}/", device))
                .then(|| PathBuf::from("/dev").join(entry.file_name()))
        })
}

/// Whether a device answers at `address` on `bus`: `None` if the bus can't be used
/// or a driver has the address.
fn answers(bus: &str, address: u16) -> Option<bool> {
    let mut device = LinuxI2CDevice::new(bus, address).ok()?;
    Some(device.smbus_read_byte().is_ok())
}

/// Identifies the board and finds its interrupt line, unless given.
fn find_board(
    prompt: &mut dyn Prompt,
    chip_path: &Path,
    given: Option<Option<Board>>,
    interrupt: Option<u32>,
) -> anyhow::Result<(Board, Option<u32>)> {
    let mut chip = Chip::new(chip_path)?;
    let mut watch = if interrupt.is_none() || given.is_none() {
        Some(InterruptWatch::new()?)
    } else {
        None
    };
    let mut line = interrupt;
    let board = match given {
        Some(Some(board)) => board,
        _ => {
            let straps_low = read(&mut chip, LINE_5)? == 0 && read(&mut chip, LINE_9)? == 0;
            let (fired_9, fired_5) = if straps_low {
                (None, None)
            } else {
                let watch = watch.as_mut().expect("watching while identifying");
                let fired_9 = watch.during(
                    &mut chip,
                    |chip| pulse(chip, LINE_9),
                    Duration::from_millis(500),
                )?;
                let fired_5 = match fired_9 {
                    Some(_) => watch.during(
                        &mut chip,
                        |chip| pulse(chip, LINE_5),
                        Duration::from_millis(500),
                    )?,
                    None => None,
                };
                (fired_9, fired_5)
            };
            match identify(straps_low, fired_9.is_some(), fired_5.is_some()) {
                Identity::Finchboard2 => {
                    prompt.say("finchboard, revised (lines 5 and 9 strapped)");
                    Board::Finchboard
                }
                Identity::Peckboard => {
                    prompt.say("peckboard (its IR emitters trigger the interrupt)");
                    line = line.or(fired_9);
                    Board::Peckboard
                }
                Identity::Finchboard3 => {
                    prompt.say("finchboard with switched IR emitters (lines 5 and 9); there's no preset for the emitter lines yet, so using the finchboard's");
                    line = line.or(fired_9);
                    Board::Finchboard
                }
                Identity::Unresponsive => {
                    if prompt.ask("No straps and no response from IR emitters. Is this a prototype finchboard?", true) {
                        Board::Finchboard
                    } else {
                        prompt.say("treating it as a peckboard whose IR emitters don't work; check them");
                        Board::Peckboard
                    }
                }
            }
        }
    };
    if line.is_none() {
        let watch = watch.as_mut().expect("watching for the interrupt");
        prompt.say(&format!(
            "Break any beam on the board, to find its connector ({} s)...",
            PECK_WAIT.as_secs()
        ));
        line = watch.during(&mut chip, |_| Ok(()), PECK_WAIT)?;
        match line {
            Some(l) => prompt.say(&format!("interrupt on line {} of {}", l, INTERRUPT_CHIP)),
            None => prompt.say("no interrupt; keeping the current interrupt line. Check the cable, or give --interrupt"),
        }
    } else if interrupt.is_none() {
        prompt.say(&format!(
            "interrupt on line {} of {}",
            line.unwrap(),
            INTERRUPT_CHIP
        ));
    }
    Ok((board, line))
}

/// Reads an expander line as an input.
fn read(chip: &mut Chip, offset: u32) -> anyhow::Result<u8> {
    Ok(chip
        .get_line(offset)?
        .request(LineRequestFlags::INPUT, 0, CONSUMER)?
        .get_value()?)
}

/// Drives an expander line low for a moment, then back high, which leaves it as an
/// input again.
fn pulse(chip: &mut Chip, offset: u32) -> anyhow::Result<()> {
    let handle = chip
        .get_line(offset)?
        .request(LineRequestFlags::OUTPUT, 0, CONSUMER)?;
    std::thread::sleep(Duration::from_millis(200));
    handle.set_value(1)?;
    Ok(())
}

/// Falling edges on the connectors' interrupt lines, each watched by a thread.
struct InterruptWatch {
    edges: mpsc::Receiver<u32>,
}

impl InterruptWatch {
    fn new() -> anyhow::Result<Self> {
        let mut chip = Chip::new(INTERRUPT_CHIP)?;
        let (sender, edges) = mpsc::channel();
        for offset in INTERRUPT_LINES {
            let handle: LineEventHandle = chip
                .get_line(offset)?
                .events(
                    LineRequestFlags::INPUT,
                    EventRequestFlags::FALLING_EDGE,
                    CONSUMER,
                )
                .map_err(|e| {
                    anyhow::anyhow!(
                        "could not watch line {} of {} ({}); is decide-core running?",
                        offset,
                        INTERRUPT_CHIP,
                        e
                    )
                })?;
            let sender = sender.clone();
            std::thread::spawn(move || {
                for event in handle {
                    if event.is_err() || sender.send(offset).is_err() {
                        break;
                    }
                }
            });
        }
        Ok(InterruptWatch { edges })
    }

    /// Clears the expander's interrupt, does `action`, and returns the line that
    /// fell within `wait`, if any.
    fn during(
        &mut self,
        chip: &mut Chip,
        action: impl FnOnce(&mut Chip) -> anyhow::Result<()>,
        wait: Duration,
    ) -> anyhow::Result<Option<u32>> {
        // Reading the port clears the interrupt; forget edges from before.
        read(chip, BEAM_LINE)?;
        std::thread::sleep(Duration::from_millis(50));
        while self.edges.try_recv().is_ok() {}
        action(chip)?;
        let fell = self.edges.recv_timeout(wait).ok();
        read(chip, BEAM_LINE)?;
        Ok(fell)
    }
}

/// Looks for a bare VL53L4CD (0x29) or VCNL4040 (0x60) on i2c-1, then i2c-2.
fn find_rangefinder(prompt: &mut dyn Prompt) -> (Option<Option<Rangefinder>>, Option<String>) {
    let mut readable = false;
    for bus in [1, 2] {
        let path = format!("/dev/i2c-{}", bus);
        for (address, kind, name) in [
            (0x29, Rangefinder::Vl53l4cd, "VL53L4CD"),
            (0x60, Rangefinder::Vcnl4040, "VCNL4040"),
        ] {
            match answers(&path, address) {
                Some(true) => {
                    prompt.say(&format!("{} at 0x{:02x} on {}", name, address, path));
                    return (Some(Some(kind)), Some(path));
                }
                Some(false) => readable = true,
                None => {}
            }
        }
    }
    if readable {
        prompt.say("no rangefinder on i2c-1 or i2c-2");
        (Some(None), None)
    } else {
        prompt.say("could not read i2c-1 or i2c-2; keeping the current rangefinder");
        (None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boards_are_told_apart_by_lines_5_and_9() {
        // revised finchboard: strapped, nothing else matters
        assert_eq!(identify(true, false, false), Identity::Finchboard2);
        // peckboard: line 9 is an emitter, line 5 a cue LED
        assert_eq!(identify(false, true, false), Identity::Peckboard);
        // a finchboard with emitters on both
        assert_eq!(identify(false, true, true), Identity::Finchboard3);
        // a prototype finchboard, or a peckboard with dead emitters
        assert_eq!(identify(false, false, false), Identity::Unresponsive);
    }
}
