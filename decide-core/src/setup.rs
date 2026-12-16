//! Builds a box's components file from the presets and what is known about the box's
//! hardware (#67), for `decide-config`.
//!
//! The proposal is the base preset plus the board's preset and a bare rangefinder's
//! (a finchboard has its own rangefinder, so it takes none),
//! merged with the current file:
//! - a component the presets name (`peck-keys`, `leds-left`, ...) that the current
//!   file already has with the same driver keeps its configuration, so local tuning
//!   such as the house light's `fake_dawn` survives; with another driver it is
//!   replaced by the preset's;
//! - the hardware that was found (the interrupt line, the expander's gpiochip) is
//!   then written into the board's components;
//! - a component the presets name that the proposal doesn't include, such as the
//!   peckboard's `leds-center` on a box that now has a finchboard, is removed;
//! - any other component, such as a lever, is kept as it is.

use crate::presets::{Preset, BASE, BOARDS};
use serde_yaml::{Mapping, Value};
use std::collections::BTreeSet;

/// The board on the cape's connector, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    Peckboard,
    Finchboard,
}

/// A rangefinder on its own, not the finchboard's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rangefinder {
    Vl53l4cd,
    Vcnl4040,
}

/// What is known about a box's hardware; anything left out keeps the current file's
/// value, or the preset's.
#[derive(Clone, Debug, Default)]
pub struct Hardware {
    pub board: Option<Board>,
    /// The line on gpiochip2 that the board's interrupt is on.
    pub interrupt_offset: Option<u32>,
    /// The board's PCF8575 expander, e.g. /dev/gpiochip4.
    pub device_chip: Option<String>,
    /// A bare rangefinder, on its own or beside a peckboard; ignored with a
    /// finchboard, which has its own.
    pub rangefinder: Option<Rangefinder>,
    /// The bare rangefinder's I²C bus, e.g. /dev/i2c-1.
    pub i2c_bus: Option<String>,
    /// Whether the box has its USB sound card. `Some(false)` leaves sound playback
    /// out, since the controller won't start without the card; `None` keeps the
    /// base preset's.
    pub sound: Option<bool>,
}

impl Hardware {
    /// The board and bare rangefinder that a components file describes, by the
    /// drivers of its `peck-keys` and `tof-sensor`; the wiring is left out, so the
    /// file's own is kept. A starting point when nothing has been detected.
    pub fn described_by(components: &Mapping) -> Hardware {
        let driver_of = |name: &str| components.get(name).map(driver);
        let board = match driver_of("peck-keys") {
            Some("PeckboardKeys") => Some(Board::Peckboard),
            Some("FinchboardKeys") => Some(Board::Finchboard),
            _ => None,
        };
        let rangefinder = match (board, driver_of("tof-sensor")) {
            (Some(Board::Finchboard), _) => None,
            (_, Some("TofSensor")) => Some(Rangefinder::Vl53l4cd),
            (_, Some("Prox4040Sensor")) => Some(Rangefinder::Vcnl4040),
            _ => None,
        };
        // A file without sound playback describes a box without a sound card; an
        // empty file describes nothing.
        let sound = (!components.is_empty()).then(|| driver_of("audio-playback").is_some());
        Hardware {
            board,
            rangefinder,
            sound,
            ..Hardware::default()
        }
    }
}

/// One difference between the current file and the proposal, for showing the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// With the wiring in its configuration, such as the interrupt line.
    Added {
        name: String,
        driver: String,
        wiring: Vec<String>,
    },
    Removed {
        name: String,
        driver: String,
    },
    /// The driver changed, so the preset's configuration replaces the old one.
    Replaced {
        name: String,
        from: String,
        to: String,
        wiring: Vec<String>,
    },
    Field {
        name: String,
        field: String,
        from: Option<String>,
        to: Option<String>,
    },
}

impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Change::Added {
                name,
                driver,
                wiring,
            } => write!(f, "+ {} ({}){}", name, driver, with_wiring(wiring)),
            Change::Removed { name, driver } => write!(f, "- {} ({})", name, driver),
            Change::Replaced {
                name,
                from,
                to,
                wiring,
            } => write!(
                f,
                "~ {}: {} replaced by {}, from the preset{}",
                name,
                from,
                to,
                with_wiring(wiring)
            ),
            Change::Field {
                name,
                field,
                from,
                to,
            } => write!(
                f,
                "~ {}: {} {} -> {}",
                name,
                field,
                from.as_deref().unwrap_or("(none)"),
                to.as_deref().unwrap_or("(none)")
            ),
        }
    }
}

fn with_wiring(wiring: &[String]) -> String {
    if wiring.is_empty() {
        String::new()
    } else {
        format!("; {}", wiring.join(", "))
    }
}

/// The configuration keys that depend on how the box is wired, shown with a
/// component that is added or replaced.
const WIRING: &[&str] = &[
    "interrupt_offset",
    "device_chip",
    "gpio_chip",
    "i2c_bus",
    "xshut",
];

/// The wiring in a component's configuration, as `key value`.
fn wiring(entry: &Value) -> Vec<String> {
    let Some(config) = config(entry) else {
        return Vec::new();
    };
    WIRING
        .iter()
        .filter_map(|key| config.get(*key).map(|v| format!("{} {}", key, show(v))))
        .collect()
}

/// The proposed components and how they differ from `current`.
pub struct Proposal {
    pub components: Mapping,
    pub changes: Vec<Change>,
    /// Components kept because no preset names them.
    pub kept: Vec<String>,
}

impl Proposal {
    /// The proposal as the text of a components file.
    pub fn to_yaml(&self) -> String {
        serde_yaml::to_string(&self.components).expect("a mapping serializes")
    }
}

/// Builds the proposal for `hardware`, merged with the current components (empty if
/// there is no file yet).
pub fn propose(hardware: &Hardware, current: &Mapping) -> Proposal {
    let mut presets: Vec<&Preset> = vec![&BASE];
    let board_preset = match hardware.board {
        Some(Board::Peckboard) => Some("peckboard"),
        Some(Board::Finchboard) => Some("finchboard"),
        None => None,
    };
    let rangefinder_preset = match (hardware.board, hardware.rangefinder) {
        (Some(Board::Finchboard), _) => None,
        (_, Some(Rangefinder::Vl53l4cd)) => Some("vl53l4cd"),
        (_, Some(Rangefinder::Vcnl4040)) => Some("vcnl4040"),
        (_, None) => None,
    };
    for name in [board_preset, rangefinder_preset].iter().flatten() {
        presets.extend(BOARDS.iter().filter(|p| p.name == *name));
    }

    let mut components = Mapping::new();
    for preset in presets {
        for (name, preset_entry) in parse(preset) {
            if driver(&preset_entry) == "AlsaPlayback" && hardware.sound == Some(false) {
                continue;
            }
            let mut entry = match current.get(&name) {
                Some(old) if driver(old) == driver(&preset_entry) => {
                    with_preset_wiring(old, &preset_entry)
                }
                _ => preset_entry,
            };
            apply_hardware(&mut entry, hardware);
            components.insert(name, entry);
        }
    }
    let managed = preset_names();
    let mut kept = Vec::new();
    for (name, entry) in current {
        let name_str = name.as_str().unwrap_or_default().to_string();
        if !components.contains_key(name) && !managed.contains(&name_str) {
            components.insert(name.clone(), entry.clone());
            kept.push(name_str);
        }
    }
    let changes = compare(current, &components);
    Proposal {
        components,
        changes,
        kept,
    }
}

/// An existing entry with the preset's wiring keys: one the preset has and the
/// entry lacks is added, such as a finchboard rangefinder's `xshut` in a file
/// written before it existed (#71), and one the preset lacks is removed, such as
/// that `xshut` once the sensor is a bare breakout. Values the entry already has
/// are kept, for `apply_hardware` to update.
fn with_preset_wiring(old: &Value, preset_entry: &Value) -> Value {
    let mut entry = old.clone();
    if let (Some(config), Some(preset)) = (
        entry.get_mut("config").and_then(Value::as_mapping_mut),
        self::config(preset_entry),
    ) {
        for key in WIRING {
            match (config.contains_key(*key), preset.get(*key)) {
                (false, Some(value)) => {
                    config.insert(Value::from(*key), value.clone());
                }
                (true, None) => {
                    config.remove(*key);
                }
                _ => {}
            }
        }
    }
    entry
}

/// Writes what was found into a board component's configuration.
fn apply_hardware(entry: &mut Value, hardware: &Hardware) {
    let driver = driver(entry).to_string();
    let Some(config) = entry.get_mut("config").and_then(Value::as_mapping_mut) else {
        return;
    };
    let mut set = |key: &str, value: Value| {
        config.insert(Value::from(key), value);
    };
    match driver.as_str() {
        "PeckboardKeys" | "FinchboardKeys" => {
            if let Some(offset) = hardware.interrupt_offset {
                set("interrupt_offset", Value::from(offset));
            }
            if let Some(chip) = &hardware.device_chip {
                set("device_chip", Value::from(chip.as_str()));
            }
        }
        "TofSensor" if hardware.board == Some(Board::Finchboard) => {
            // the board's own sensor, whose XSHUT is on the expander
            if let (Some(chip), Some(xshut)) = (
                &hardware.device_chip,
                config.get_mut("xshut").and_then(Value::as_mapping_mut),
            ) {
                xshut.insert(Value::from("chip"), Value::from(chip.as_str()));
            }
        }
        "TofSensor" | "Prox4040Sensor" if hardware.board != Some(Board::Finchboard) => {
            if let Some(bus) = &hardware.i2c_bus {
                set("i2c_bus", Value::from(bus.as_str()));
            }
        }
        "RGBLed" | "MonoLed" => {
            if let Some(chip) = &hardware.device_chip {
                set("gpio_chip", Value::from(chip.as_str()));
            }
        }
        _ => {}
    }
}

/// The differences between two sets of components, in the new set's order, then
/// removals.
fn compare(old: &Mapping, new: &Mapping) -> Vec<Change> {
    let mut changes = Vec::new();
    for (name, entry) in new {
        let name_str = name.as_str().unwrap_or_default().to_string();
        match old.get(name) {
            None => changes.push(Change::Added {
                name: name_str,
                driver: driver(entry).to_string(),
                wiring: wiring(entry),
            }),
            Some(old_entry) if driver(old_entry) != driver(entry) => {
                changes.push(Change::Replaced {
                    name: name_str,
                    from: driver(old_entry).to_string(),
                    to: driver(entry).to_string(),
                    wiring: wiring(entry),
                })
            }
            Some(old_entry) => {
                let empty = Mapping::new();
                let old_config = config(old_entry).unwrap_or(&empty);
                let new_config = config(entry).unwrap_or(&empty);
                let fields: BTreeSet<String> = old_config
                    .keys()
                    .chain(new_config.keys())
                    .filter_map(|k| k.as_str().map(str::to_string))
                    .collect();
                for field in fields {
                    let from = old_config.get(field.as_str());
                    let to = new_config.get(field.as_str());
                    if from != to {
                        changes.push(Change::Field {
                            name: name_str.clone(),
                            field,
                            from: from.map(show),
                            to: to.map(show),
                        });
                    }
                }
            }
        }
    }
    for (name, entry) in old {
        if !new.contains_key(name) {
            changes.push(Change::Removed {
                name: name.as_str().unwrap_or_default().to_string(),
                driver: driver(entry).to_string(),
            });
        }
    }
    changes
}

/// Every component name the presets use; these are the ones the proposal manages.
fn preset_names() -> BTreeSet<String> {
    std::iter::once(&BASE)
        .chain(BOARDS)
        .flat_map(|p| parse(p).into_iter())
        .filter_map(|(name, _)| name.as_str().map(str::to_string))
        .collect()
}

fn parse(preset: &Preset) -> Mapping {
    serde_yaml::from_str(preset.contents).expect("presets are tested to parse")
}

fn driver(entry: &Value) -> &str {
    entry.get("driver").and_then(Value::as_str).unwrap_or("")
}

fn config(entry: &Value) -> Option<&Mapping> {
    entry.get("config").and_then(Value::as_mapping)
}

/// A value on one line: scalars as YAML, sequences as `[a, b]`.
fn show(value: &Value) -> String {
    match value {
        Value::Sequence(items) => {
            let items: Vec<String> = items.iter().map(show).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Mapping(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", show(k), show(v)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check_config;

    fn finchboard_on(line: u32) -> Hardware {
        Hardware {
            board: Some(Board::Finchboard),
            interrupt_offset: Some(line),
            device_chip: Some("/dev/gpiochip5".into()),
            rangefinder: None,
            i2c_bus: None,
            sound: Some(true),
        }
    }

    fn valid(proposal: &Proposal) {
        let report = check_config(proposal.to_yaml().as_bytes()).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report);
        assert!(report.warnings.is_empty(), "{:?}", report);
    }

    #[test]
    fn a_new_box_gets_the_presets_with_its_wiring() {
        let proposal = propose(&finchboard_on(23), &Mapping::new());
        valid(&proposal);
        let c = &proposal.components;
        assert_eq!(c["peck-keys"]["config"]["interrupt_offset"], 23);
        assert_eq!(c["peck-keys"]["config"]["device_chip"], "/dev/gpiochip5");
        assert_eq!(c["leds-center"]["config"]["gpio_chip"], "/dev/gpiochip5");
        assert_eq!(c["house-light"]["driver"], "HouseLight");
        assert_eq!(proposal.changes.len(), 8, "{:?}", proposal.changes);
        assert!(proposal
            .changes
            .iter()
            .all(|c| matches!(c, Change::Added { .. })));
    }

    #[test]
    fn local_tuning_survives_and_only_the_wiring_changes() {
        let mut current = propose(&finchboard_on(25), &Mapping::new()).components;
        current["house-light"]["config"]["fake_dawn"] = Value::from(6);
        let proposal = propose(&finchboard_on(23), &current);
        valid(&proposal);
        assert_eq!(proposal.components["house-light"]["config"]["fake_dawn"], 6);
        assert_eq!(
            proposal.changes,
            vec![Change::Field {
                name: "peck-keys".into(),
                field: "interrupt_offset".into(),
                from: Some("25".into()),
                to: Some("23".into()),
            }]
        );
        assert_eq!(
            proposal.changes[0].to_string(),
            "~ peck-keys: interrupt_offset 25 -> 23"
        );
    }

    // A finchboard file written before #71 gains the rangefinder's XSHUT line, on
    // the expander's chip, and keeps a sensor that was turned off.
    #[test]
    fn a_finchboard_rangefinder_gets_its_xshut_line() {
        let proposal = propose(&finchboard_on(25), &Mapping::new());
        valid(&proposal);
        let xshut = &proposal.components["tof-sensor"]["config"]["xshut"];
        assert_eq!(xshut["chip"], "/dev/gpiochip5");
        assert_eq!(xshut["line"], 2);

        let mut current = proposal.components;
        let tof = current["tof-sensor"]["config"].as_mapping_mut().unwrap();
        tof.remove("xshut");
        tof.insert("enabled".into(), false.into());
        let proposal = propose(&finchboard_on(25), &current);
        valid(&proposal);
        let tof = &proposal.components["tof-sensor"]["config"];
        assert_eq!(tof["xshut"]["chip"], "/dev/gpiochip5");
        assert_eq!(tof["enabled"], false);
        assert_eq!(
            proposal
                .changes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["~ tof-sensor: xshut (none) -> {chip: /dev/gpiochip5, line: 2}"]
        );
    }

    // The finchboard's sensor moved to a bare breakout: the same driver, so the
    // entry and its tuning are kept, but not the board's XSHUT line.
    #[test]
    fn a_bare_rangefinder_loses_the_finchboards_xshut_line() {
        let mut current = propose(&finchboard_on(25), &Mapping::new()).components;
        current["tof-sensor"]["config"]["max_range"] = Value::from(150);
        let bare = Hardware {
            rangefinder: Some(Rangefinder::Vl53l4cd),
            i2c_bus: Some("/dev/i2c-2".into()),
            ..Hardware::default()
        };
        let proposal = propose(&bare, &current);
        valid(&proposal);
        let tof = &proposal.components["tof-sensor"]["config"];
        assert!(tof.get("xshut").is_none());
        assert_eq!(tof["max_range"], 150);
        assert_eq!(tof["i2c_bus"], "/dev/i2c-2");
    }

    #[test]
    fn nothing_changes_when_the_file_matches() {
        let current = propose(&finchboard_on(23), &Mapping::new()).components;
        assert!(propose(&finchboard_on(23), &current).changes.is_empty());
        // and nothing found keeps the file's wiring
        assert!(propose(
            &Hardware {
                board: Some(Board::Finchboard),
                ..Hardware::default()
            },
            &current
        )
        .changes
        .is_empty());
    }

    #[test]
    fn a_new_board_replaces_the_old_ones_components() {
        let peckboard = Hardware {
            board: Some(Board::Peckboard),
            ..finchboard_on(24)
        };
        let mut current = propose(&peckboard, &Mapping::new()).components;
        let lever: Value =
            serde_yaml::from_str("{driver: GpioSwitch, config: {chip: /dev/gpiochip3, line: 16}}")
                .unwrap();
        current.insert("lever".into(), lever);
        let proposal = propose(&finchboard_on(24), &current);
        valid(&proposal);
        let changes: Vec<String> = proposal.changes.iter().map(|c| c.to_string()).collect();
        assert!(
            changes.contains(
                &"~ peck-keys: PeckboardKeys replaced by FinchboardKeys, from the preset; interrupt_offset 24, device_chip /dev/gpiochip5".into()
            ),
            "{:?}",
            changes
        );
        assert!(
            changes.contains(&"~ leds-center: RGBLed replaced by MonoLed, from the preset; gpio_chip /dev/gpiochip5".into()),
            "{:?}",
            changes
        );
        assert!(
            changes.contains(&"+ tof-sensor (TofSensor); i2c_bus /dev/i2c-1, xshut {chip: /dev/gpiochip5, line: 2}".into()),
            "{:?}",
            changes
        );
        // a component no preset names is kept
        assert_eq!(proposal.kept, vec!["lever".to_string()]);
        assert_eq!(proposal.components["lever"]["driver"], "GpioSwitch");
    }

    #[test]
    fn a_file_describes_its_own_hardware() {
        for hardware in [
            finchboard_on(23),
            Hardware {
                board: Some(Board::Peckboard),
                ..finchboard_on(23)
            },
            Hardware {
                rangefinder: Some(Rangefinder::Vcnl4040),
                ..Hardware::default()
            },
            Hardware {
                board: Some(Board::Peckboard),
                rangefinder: Some(Rangefinder::Vcnl4040),
                ..finchboard_on(23)
            },
            Hardware::default(),
        ] {
            let current = propose(&hardware, &Mapping::new()).components;
            let described = Hardware::described_by(&current);
            assert_eq!(described.board, hardware.board);
            assert_eq!(described.rangefinder, hardware.rangefinder);
            assert!(propose(&described, &current).changes.is_empty());
        }
    }

    #[test]
    fn a_box_without_a_sound_card_has_no_sound_playback() {
        let silent = Hardware {
            sound: Some(false),
            ..finchboard_on(23)
        };
        let proposal = propose(&silent, &Mapping::new());
        valid(&proposal);
        assert!(!proposal.components.contains_key("audio-playback"));
        // and the file then describes a box without one
        let current = proposal.components;
        assert_eq!(Hardware::described_by(&current).sound, Some(false));
        assert!(propose(&Hardware::described_by(&current), &current)
            .changes
            .is_empty());
        // a sound card plugged in later brings it back
        let proposal = propose(&finchboard_on(23), &current);
        assert_eq!(
            proposal.changes,
            vec![Change::Added {
                name: "audio-playback".into(),
                driver: "AlsaPlayback".into(),
                wiring: vec![],
            }]
        );
    }

    #[test]
    fn a_peckboard_can_have_a_bare_rangefinder_but_a_finchboard_cannot() {
        let peckboard = Hardware {
            board: Some(Board::Peckboard),
            rangefinder: Some(Rangefinder::Vcnl4040),
            i2c_bus: Some("/dev/i2c-2".into()),
            ..finchboard_on(24)
        };
        let proposal = propose(&peckboard, &Mapping::new());
        valid(&proposal);
        let c = &proposal.components;
        assert_eq!(c["peck-keys"]["driver"], "PeckboardKeys");
        assert_eq!(c["tof-sensor"]["driver"], "Prox4040Sensor");
        assert_eq!(c["tof-sensor"]["config"]["i2c_bus"], "/dev/i2c-2");
        let finchboard = Hardware {
            board: Some(Board::Finchboard),
            ..peckboard
        };
        let proposal = propose(&finchboard, &Mapping::new());
        valid(&proposal);
        let tof = &proposal.components["tof-sensor"];
        assert_eq!(tof["driver"], "TofSensor");
        assert_eq!(tof["config"]["i2c_bus"], "/dev/i2c-1");
    }

    #[test]
    fn a_box_without_its_rangefinder_loses_it() {
        let bare = Hardware {
            rangefinder: Some(Rangefinder::Vl53l4cd),
            ..Hardware::default()
        };
        let current = propose(&bare, &Mapping::new()).components;
        assert_eq!(current["tof-sensor"]["config"]["i2c_bus"], "/dev/i2c-1");
        let proposal = propose(&Hardware::default(), &current);
        valid(&proposal);
        assert_eq!(
            proposal.changes,
            vec![Change::Removed {
                name: "tof-sensor".into(),
                driver: "TofSensor".into()
            }]
        );
    }
}
