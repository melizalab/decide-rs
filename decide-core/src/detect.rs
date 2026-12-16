//! Finds a box's hardware for `decide-config` (#67): the board on the cape and which
//! connector it is on, a bare rangefinder, and the sound card. Run it with
//! decide-core stopped, which otherwise holds the interrupt lines and the I²C bus.
//!
//! The board is a PCF8575 expander on i2c-1, and its type comes from lines 5 and 9
//! (see `../finchboard` for the board designs):
//! - the revised finchboard straps both to ground (JP4, JP3);
//! - on a peckboard, line 9 is an IR emitter: turning it off breaks a beam, so the
//!   expander's interrupt falls on the connector's line, 22-25 on gpiochip2;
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
    /// Nothing responded: a prototype finchboard, or a peckboard whose emitters
    /// don't work; asked.
    Unresponsive,
}

/// Identifies the board from lines 5 and 9: whether both read low, and whether
/// pulsing line 9 low made the interrupt fall.
pub fn identify(straps_low: bool, line_9_fires: bool) -> Identity {
    match (straps_low, line_9_fires) {
        (true, _) => Identity::Finchboard2,
        (false, true) => Identity::Peckboard,
        (false, false) => Identity::Unresponsive,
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

/// Finds the hardware. `board`, `interrupt` and `rangefinder` are what the user
/// gave: detection doesn't look for those actively (no pulses, no peck, no offer to
/// register the expander), but notes when what is connected disagrees.
pub fn detect(
    prompt: &mut dyn Prompt,
    board: Option<Option<Board>>,
    interrupt: Option<u32>,
    rangefinder: Option<Option<Rangefinder>>,
) -> anyhow::Result<Detected> {
    if let Some(pid) = running_controller() {
        anyhow::bail!(
            "decide-core is running (pid {}); stop it first, or use --no-detect",
            pid
        );
    }
    let mut found = Detected::default();
    // whether the box has a finchboard, which has its own rangefinder; otherwise a
    // bare one is looked for. None if that can't be told.
    let has_finchboard = if board == Some(None) {
        if let Some(address) = expander_present() {
            prompt.say(&format!(
                "note: a PCF8575 is at 0x{:02x} on i2c-{}, but --board none leaves the board out",
                address, CAPE_BUS
            ));
        }
        Some(false)
    } else {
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
                Some(identified == Board::Finchboard)
            }
            Expander::Absent => {
                prompt.say(&format!("no board: no PCF8575 on i2c-{}", CAPE_BUS));
                found.board = Some(None);
                Some(false)
            }
            Expander::Unknown => None,
        }
    };
    match (has_finchboard, rangefinder) {
        (Some(true), _) => {
            found.rangefinder = Some(None);
            // The finchboard's own VL53L4CD is at 0x29 on the cape's bus; any other
            // sensor is left to the user.
            let own = format!("/dev/i2c-{}", CAPE_BUS);
            for (kind, bus) in all_rangefinders() {
                if !(kind == Rangefinder::Vl53l4cd && bus == own) {
                    prompt.say(&format!(
                        "note: a {} answers at 0x{:02x} on {}; decide-config configures only the finchboard's own rangefinder, so add it by hand under another name",
                        rangefinder_name(kind),
                        rangefinder_address(kind),
                        bus
                    ));
                }
            }
        }
        (Some(false), None) => {
            let scan = scan_rangefinders();
            match &scan.found {
                Some((kind, bus)) => {
                    prompt.say(&format!(
                        "{} at 0x{:02x} on {}",
                        rangefinder_name(*kind),
                        rangefinder_address(*kind),
                        bus
                    ));
                    found.rangefinder = Some(Some(*kind));
                    found.i2c_bus = Some(bus.clone());
                }
                None if scan.readable => {
                    prompt.say("no rangefinder on i2c-1 or i2c-2");
                    found.rangefinder = Some(None);
                }
                None => {
                    prompt.say("could not read i2c-1 or i2c-2; keeping the current rangefinder")
                }
            }
        }
        (Some(false), Some(given)) => {
            let scan = scan_rangefinders();
            match (given, &scan.found) {
                (Some(kind), Some((other, _))) if *other != kind => prompt.say(&format!(
                    "note: a {} answers, but --rangefinder adds a {}",
                    rangefinder_name(*other),
                    rangefinder_name(kind)
                )),
                (Some(kind), None) if scan.readable => {
                    let mut note = format!(
                        "note: nothing answers at 0x{:02x} on i2c-1 or i2c-2, but --rangefinder adds a {}",
                        rangefinder_address(kind),
                        rangefinder_name(kind)
                    );
                    if kind == Rangefinder::Vl53l4cd {
                        note.push_str(
                            "; a finchboard's VL53L4CD may be in shutdown (gpioset gpiochip4 2=1)",
                        );
                    }
                    prompt.say(&note);
                }
                (None, Some((other, bus))) => prompt.say(&format!(
                    "note: a {} answers on {}, but --rangefinder none leaves it out",
                    rangefinder_name(*other),
                    bus
                )),
                _ => {}
            }
        }
        (None, _) => {}
    }
    // Without the USB sound card, ALSA may not be loaded at all, so /proc/asound
    // may be missing too; either way there is no card 1 to play to.
    let card = Path::new("/proc/asound/card1").exists();
    if !card {
        prompt.say("no sound card 1 (hw:1): leaving out sound playback; run decide-config again after plugging in the USB sound card");
    }
    found.sound = Some(card);
    Ok(found)
}

/// The address of a PCF8575 on the cape's bus, registered or answering, without
/// doing anything to it beyond a read.
fn expander_present() -> Option<u16> {
    let bus = format!("/dev/i2c-{}", CAPE_BUS);
    EXPANDER_ADDRESSES.clone().find(|&a| {
        registered_expander(a).map_or(false, |chip| connected(&chip))
            || answers(&bus, a) == Some(true)
    })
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
            if connected(&chip) {
                return Expander::Found { address, chip };
            }
            prompt.say(&format!(
                "a PCF8575 is registered at 0x{:02x}, but doesn't answer: no board connected",
                address
            ));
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

/// Whether the expander behind a registered gpiochip answers: the kernel keeps a
/// registration after the board is unplugged, and only an access finds that out.
fn connected(chip: &Path) -> bool {
    Chip::new(chip)
        .map_err(anyhow::Error::from)
        .and_then(|mut chip| read(&mut chip, BEAM_LINE))
        .is_ok()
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
            let fired_9 = if straps_low {
                None
            } else {
                let watch = watch.as_mut().expect("watching while identifying");
                watch.during(
                    &mut chip,
                    |chip| pulse(chip, LINE_9),
                    Duration::from_millis(500),
                )?
            };
            match identify(straps_low, fired_9.is_some()) {
                Identity::Finchboard2 => {
                    prompt.say("finchboard, revised (lines 5 and 9 strapped)");
                    Board::Finchboard
                }
                Identity::Peckboard => {
                    prompt.say("peckboard (its IR emitters trigger the interrupt)");
                    line = line.or(fired_9);
                    Board::Peckboard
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
    // A peckboard named with --board hasn't had its emitters pulsed yet; that
    // finds its connector without a peck.
    if line.is_none() && board == Board::Peckboard && given.is_some() {
        let watch = watch.as_mut().expect("watching for the interrupt");
        line = watch.during(
            &mut chip,
            |chip| pulse(chip, LINE_9),
            Duration::from_millis(500),
        )?;
        if line.is_none() {
            prompt.say("no interrupt from the IR emitters; check them");
        }
    }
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

fn rangefinder_name(kind: Rangefinder) -> &'static str {
    match kind {
        Rangefinder::Vl53l4cd => "VL53L4CD",
        Rangefinder::Vcnl4040 => "VCNL4040",
    }
}

fn rangefinder_address(kind: Rangefinder) -> u16 {
    match kind {
        Rangefinder::Vl53l4cd => 0x29,
        Rangefinder::Vcnl4040 => 0x60,
    }
}

/// What answers at the rangefinders' addresses on i2c-1, then i2c-2.
struct Scan {
    found: Option<(Rangefinder, String)>,
    /// whether either bus could be read at all
    readable: bool,
}

/// Every rangefinder that answers on i2c-1 and i2c-2.
fn all_rangefinders() -> Vec<(Rangefinder, String)> {
    let mut found = Vec::new();
    for bus in [1, 2] {
        let path = format!("/dev/i2c-{}", bus);
        for kind in [Rangefinder::Vl53l4cd, Rangefinder::Vcnl4040] {
            if answers(&path, rangefinder_address(kind)) == Some(true) {
                found.push((kind, path.clone()));
            }
        }
    }
    found
}

fn scan_rangefinders() -> Scan {
    let mut readable = false;
    for bus in [1, 2] {
        let path = format!("/dev/i2c-{}", bus);
        for kind in [Rangefinder::Vl53l4cd, Rangefinder::Vcnl4040] {
            match answers(&path, rangefinder_address(kind)) {
                Some(true) => {
                    return Scan {
                        found: Some((kind, path)),
                        readable: true,
                    }
                }
                Some(false) => readable = true,
                None => {}
            }
        }
    }
    Scan {
        found: None,
        readable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boards_are_told_apart_by_lines_5_and_9() {
        // revised finchboard: strapped, nothing else matters
        assert_eq!(identify(true, false), Identity::Finchboard2);
        // peckboard: line 9 is an IR emitter
        assert_eq!(identify(false, true), Identity::Peckboard);
        // a prototype finchboard, or a peckboard with dead emitters
        assert_eq!(identify(false, false), Identity::Unresponsive);
    }
}
