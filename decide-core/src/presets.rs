//! Starting configurations for the boxes (#67): a base that every box has, and one
//! board preset for the box's keys or sensor. A box's `components.yml` is the base
//! followed by a board preset, with its wiring adjusted. The files are in
//! `decide-core/presets/`, where they can also be copied by hand.

/// A starting configuration: a fragment of a components file.
pub struct Preset {
    /// The file name, without `.yml`.
    pub name: &'static str,
    /// The file's contents, a components map.
    pub contents: &'static str,
}

/// The components every box has: the house light, the stepper motor and sound.
pub const BASE: Preset = Preset {
    name: "base",
    contents: include_str!("../presets/base.yml"),
};

/// The board presets; a box has one of them, added to `BASE`.
pub const BOARDS: &[Preset] = &[
    Preset {
        name: "finchboard",
        contents: include_str!("../presets/finchboard.yml"),
    },
    Preset {
        name: "peckboard",
        contents: include_str!("../presets/peckboard.yml"),
    },
    Preset {
        name: "vl53l4cd",
        contents: include_str!("../presets/vl53l4cd.yml"),
    },
    Preset {
        name: "vcnl4040",
        contents: include_str!("../presets/vcnl4040.yml"),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check_config;
    use std::collections::BTreeSet;

    fn names(preset: &Preset) -> BTreeSet<String> {
        let map: std::collections::HashMap<String, serde_yaml::Value> =
            serde_yaml::from_str(preset.contents).unwrap();
        map.into_keys().collect()
    }

    #[test]
    fn every_preset_file_is_listed() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/presets");
        let files: BTreeSet<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let listed: BTreeSet<String> = std::iter::once(&BASE)
            .chain(BOARDS)
            .map(|preset| format!("{}.yml", preset.name))
            .collect();
        assert_eq!(files, listed);
    }

    #[test]
    fn base_and_each_board_make_a_valid_config() {
        for board in BOARDS {
            // what `cat base.yml <board>.yml` gives
            let config = format!("{}{}", BASE.contents, board.contents);
            let report = check_config(config.as_bytes()).unwrap();
            assert!(report.errors.is_empty(), "{}: {:?}", board.name, report);
            assert!(report.warnings.is_empty(), "{}: {:?}", board.name, report);
            let shared: Vec<_> = names(&BASE).intersection(&names(board)).cloned().collect();
            assert!(shared.is_empty(), "{} repeats {:?}", board.name, shared);
        }
    }

    #[test]
    fn presets_use_the_names_py_crust_expects() {
        let base = names(&BASE);
        for name in ["house-light", "stepper-motor", "audio-playback"] {
            assert!(base.contains(name), "base has no {}", name);
        }
        for board in BOARDS {
            let names = names(board);
            let expected: &[&str] = match board.name {
                "finchboard" => &[
                    "peck-keys",
                    "leds-left",
                    "leds-center",
                    "leds-right",
                    "tof-sensor",
                ],
                "peckboard" => &["peck-keys", "leds-left", "leds-center", "leds-right"],
                _ => &["tof-sensor"],
            };
            let expected: BTreeSet<String> = expected.iter().map(|s| s.to_string()).collect();
            assert_eq!(names, expected, "{}", board.name);
        }
    }
}
