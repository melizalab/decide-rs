//! Sets up a box's components file from the presets (#67): proposes the
//! components for the box's board, shows how that differs from the current file,
//! and writes it, keeping the old file as a backup.
use anyhow::Context;
use argh::FromArgs;
use decide_core::setup::{propose, Board, Hardware, Rangefinder};
use serde_yaml::Mapping;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(FromArgs)]
/// Set up decide-core's components file from the presets: base.yml plus the box's
/// board. Shows the changes to the current file and asks before writing it; the
/// old file is kept as a backup. Components the presets don't name, such as a
/// lever, are kept, and so are settings in the current file, apart from the
/// wiring given here. What isn't given comes from the current file.
struct Args {
    /// the components file (default: ~/.config/decide/components.yml)
    #[argh(option)]
    file: Option<PathBuf>,
    /// the board: peckboard, finchboard or none
    #[argh(option)]
    board: Option<String>,
    /// the board's interrupt line on gpiochip2: 22-25, by cape connector
    #[argh(option)]
    interrupt: Option<u32>,
    /// the board's PCF8575 gpiochip, e.g. /dev/gpiochip4 (see gpiodetect)
    #[argh(option)]
    device_chip: Option<String>,
    /// a rangefinder without a board: vl53l4cd, vcnl4040 or none
    #[argh(option)]
    rangefinder: Option<String>,
    /// only show the changes; exit 1 if there are any
    #[argh(switch)]
    check: bool,
    /// write without asking
    #[argh(switch)]
    yes: bool,
}

fn main() {
    match run(argh::from_env()) {
        Ok(status) => std::process::exit(status),
        Err(e) => {
            eprintln!("decide-config: {:#}", e);
            std::process::exit(2);
        }
    }
}

fn run(args: Args) -> anyhow::Result<i32> {
    let path = match args.file {
        Some(path) => path,
        None => decide_core::config_path()?,
    };
    let current: Mapping = if path.exists() {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        serde_yaml::from_str::<Option<Mapping>>(&text)
            .with_context(|| format!("{} is not a components file", path.display()))?
            .unwrap_or_default()
    } else {
        Mapping::new()
    };

    let mut hardware = Hardware::described_by(&current);
    if let Some(board) = args.board.as_deref() {
        hardware.board = match board {
            "peckboard" => Some(Board::Peckboard),
            "finchboard" => Some(Board::Finchboard),
            "none" => None,
            other => anyhow::bail!("unknown board {:?}: peckboard, finchboard or none", other),
        };
    }
    if let Some(rangefinder) = args.rangefinder.as_deref() {
        hardware.rangefinder = match rangefinder {
            "vl53l4cd" => Some(Rangefinder::Vl53l4cd),
            "vcnl4040" => Some(Rangefinder::Vcnl4040),
            "none" => None,
            other => anyhow::bail!(
                "unknown rangefinder {:?}: vl53l4cd, vcnl4040 or none",
                other
            ),
        };
    }
    hardware.interrupt_offset = args.interrupt;
    hardware.device_chip = args.device_chip;
    if hardware.board.is_some() && hardware.rangefinder.is_some() {
        eprintln!("note: --rangefinder is ignored with a board; a finchboard has its own");
    }

    let proposal = propose(&hardware, &current);
    for name in &proposal.kept {
        println!("  {}: kept as it is (not from a preset)", name);
    }
    if proposal.changes.is_empty() {
        println!("{}: no changes", path.display());
        return Ok(0);
    }
    println!("Changes to {}:", path.display());
    for change in &proposal.changes {
        println!("  {}", change);
    }
    let text = proposal.to_yaml();
    let report = decide_core::check_config(text.as_bytes())?;
    for warning in &report.warnings {
        println!("warning: {}", warning);
    }
    if !report.errors.is_empty() {
        for error in &report.errors {
            println!("error: {}", error);
        }
        anyhow::bail!("the proposed file is not valid; nothing written");
    }
    if args.check {
        return Ok(1);
    }
    if !args.yes && !confirm(&format!("Write {}? [y/N] ", path.display()))? {
        println!("nothing written");
        return Ok(1);
    }
    write(&path, &text)?;
    Ok(0)
}

fn confirm(question: &str) -> anyhow::Result<bool> {
    print!("{}", question);
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// Writes the file, after copying the old one to `<file>.bak-<time>`.
fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    let now = time::OffsetDateTime::now_utc();
    let stamp = now
        .format(time::macros::format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .unwrap_or_default();
    if path.exists() {
        let backup = PathBuf::from(format!("{}.bak-{}", path.display(), stamp));
        std::fs::copy(path, &backup)
            .with_context(|| format!("could not back up {}", path.display()))?;
        println!("kept the old file as {}", backup.display());
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    let header = format!(
        "# decide-core components, written by decide-config {} on {}\n",
        env!("CARGO_PKG_VERSION"),
        stamp
    );
    std::fs::write(path, header + text)
        .with_context(|| format!("could not write {}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}
