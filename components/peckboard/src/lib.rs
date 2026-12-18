use async_trait::async_trait;
use decide_protocol::{error::DecideError, Component, StateSender};
use futures::stream::{Stream, StreamExt};
use gpio_cdev::{
    AsyncLineEventHandle, Chip, EventRequestFlags, EventType, LineEvent, LineRequestFlags,
    MultiLineHandle,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::path::Path;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::{self, task::JoinHandle, time::Duration};

pub struct PeckboardKeys {
    state_sender: StateSender,
    task_handle: Option<JoinHandle<()>>,
    last_state: Arc<Mutex<proto::KeyState>>,
    /// The IR emitters, held so shutdown can turn them off (#34).
    ir_handle: Option<MultiLineHandle>,
}

pub struct FinchboardKeys {
    state_sender: StateSender,
    task_handle: Option<JoinHandle<()>>,
    last_state: Arc<Mutex<proto::KeyState>>,
}

#[async_trait]
impl Component for PeckboardKeys {
    type State = proto::KeyState;
    type Params = proto::KeyParams;
    type Config = PeckboardConfig;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/KeyState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/KeyParams";

    fn new(_config: Self::Config, sender: StateSender) -> Self {
        PeckboardKeys {
            state_sender: sender,
            task_handle: None,
            ir_handle: None,
            last_state: Arc::new(Mutex::new(proto::KeyState::default())),
        }
    }

    async fn init(&mut self, config: Self::Config) {
        // Checked here rather than in new(), so a missing board stops startup
        // cleanly (#68).
        if !Path::new("/sys/class/i2c-adapter/i2c-1/1-0020").exists() {
            panic!("{}", PeckError::MissingDevice);
        };
        let sender = self.state_sender.clone();
        let last_state = self.last_state.clone();

        let mut chip4 = Chip::new(&config.device_chip)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioChipError {
                    dev: config.device_chip.clone(),
                }
                .into(),
            })
            .unwrap();
        // Turn the IR emitters on, and keep the handle to turn them off on shutdown.
        let ir_handle = chip4
            .get_lines(&config.ir_offsets)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioLineReqError {
                    lines: config.ir_offsets.clone(),
                    dev: config.device_chip.clone(),
                }
                .into(),
            })
            .unwrap()
            .request(LineRequestFlags::OUTPUT, &[1, 1, 1], "peck-key-ir")
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioFlagReqError {
                    lines: config.ir_offsets.clone(),
                    flag: "OUTPUT".to_string(),
                }
                .into(),
            })
            .unwrap();
        self.ir_handle = Some(ir_handle);

        // Open the lines before spawning the task, so a failure stops startup (#68).
        let mut chip2 = Chip::new(&config.interrupt_chip)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioChipError {
                    dev: config.interrupt_chip.clone(),
                }
                .into(),
            })
            .unwrap();
        let interrupt_offset = chip2
            .get_line(config.interrupt_offset.clone())
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioLineReqError {
                    lines: vec![config.interrupt_offset],
                    dev: config.interrupt_chip.clone(),
                }
                .into(),
            })
            .unwrap();
        let mut interrupt = AsyncLineEventHandle::new(
            interrupt_offset
                .events(
                    LineRequestFlags::INPUT,
                    EventRequestFlags::BOTH_EDGES, // we're interested in capturing FALLING_EDGE
                    "peck-key-interrupt",          // but oddly setting flags to FALLING_EDGE still
                ) // gives us both edges.
                .map_err(|_e| DecideError::Component {
                    source: PeckError::GpioFlagReqError {
                        lines: vec![config.interrupt_offset],
                        flag: "INPUT".to_string(),
                    }
                    .into(),
                })
                .unwrap(),
        )
        .map_err(|_e| DecideError::Component {
            source: PeckError::GpioAsyncLineError {
                line: config.interrupt_offset,
            }
            .into(),
        })
        .unwrap();

        let key_handles: MultiLineHandle = chip4
            .get_lines(&config.key_offsets)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioLineReqError {
                    lines: config.key_offsets.clone(),
                    dev: config.device_chip.clone(),
                }
                .into(),
            })
            .unwrap()
            .request(LineRequestFlags::INPUT, &[0, 0, 0], "peck-keys")
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioFlagReqError {
                    lines: config.key_offsets.clone(),
                    flag: "INPUT".to_string(),
                }
                .into(),
            })
            .unwrap();

        self.task_handle = Some(tokio::spawn(async move {
            // Reads the keys once, records the state, and publishes it if it changed
            // and a key is down. Returns whether all keys are up.
            let read_keys = || {
                let values = retry("peck-key read", || key_handles.get_values())
                    .map_err(|_e: gpio_cdev::Error| DecideError::Component {
                        source: PeckError::GpioLineGetError.into(),
                    })
                    .unwrap();
                let state = Self::State {
                    peck_left: values[2] != 0,
                    peck_center: values[1] != 0,
                    peck_right: values[0] != 0,
                };
                let changed = record_state(&last_state, &state);
                // A release is recorded for get_state but not published.
                if values.iter().all(|&i| i == 0) {
                    tracing::debug!("peck-key interrupted - all keys up, not published");
                    return true;
                } else if changed {
                    tracing::info!(
                        "peck-key interrupted - [right, center, left] values {:?}",
                        values
                    );
                    Self::send_state(&state, &sender);
                } else {
                    tracing::debug!(
                        "peck-key interrupted - [right, center, left] values {:?}, unchanged",
                        values
                    );
                }
                false
            };

            'poll: loop {
                match interrupt.next().await {
                    Some(event) => {
                        let evt = event.unwrap().event_type();
                        if (evt == EventType::FallingEdge) | (evt == EventType::RisingEdge)
                            && read_keys()
                        {
                            continue 'poll;
                        }
                    }
                    None => {
                        tracing::error!("{PECK_STREAM_ENDED}");
                        return;
                    }
                };
                // Let the line settle. Edges in this window aren't read as they come.
                // A falling edge means a key changed since the last read, and the
                // PCF8575 holds its interrupt low until the port is read again (or the
                // input changes back), so no further edge would come: read once more
                // after the window, or the change is lost and, since a repeated state
                // isn't published, the next peck with it (#61). A rising edge needs no
                // read: it comes from the read itself, or from the keys returning to
                // their last-read state.
                let Some(missed_change) = settle(&mut interrupt).await else {
                    tracing::error!("{PECK_STREAM_ENDED}");
                    return;
                };
                if missed_change {
                    tracing::trace!("peck-key interrupt fell while settling; reading again");
                    read_keys();
                }
            }
        }));
        tracing::info!("peck-key initiated");
    }

    fn change_state(&mut self, _state: Self::State) -> decide_protocol::Result<()> {
        tracing::error!("change state not implemented for peckboard keys.");
        Ok(())
    }

    fn set_parameters(&mut self, _params: Self::Params) -> decide_protocol::Result<()> {
        tracing::error!("PeckKeys set_params is empty. Make sure your script isn't using it without good reason");
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        self.last_state.lock().unwrap().clone()
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {}
    }

    async fn shutdown(&mut self) {
        if let Some(task_handle) = self.task_handle.take() {
            task_handle.abort();
            match task_handle.await {
                Err(e) if e.is_cancelled() => {}
                // A panic, such as failing to open the hardware at startup (#37).
                Err(e) => tracing::error!("peck-key task failed: {e}"),
                Ok(()) => tracing::warn!("peck-key task had already stopped"),
            }
        }
        // The lines keep their value once released, so the emitters stay off.
        if let Some(ir_handle) = self.ir_handle.take() {
            match ir_handle.set_values(&vec![0; ir_handle.num_lines()]) {
                Ok(()) => tracing::debug!("peck-key IR emitters off"),
                Err(e) => tracing::error!("could not turn off the peck-key IR emitters: {}", e),
            }
        }
    }
}

#[async_trait]
impl Component for FinchboardKeys {
    type State = proto::KeyState;
    type Params = proto::KeyParams;
    type Config = FinchboardConfig;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/KeyState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/KeyParams";

    fn new(_config: Self::Config, sender: StateSender) -> Self {
        FinchboardKeys {
            state_sender: sender,
            task_handle: None,
            last_state: Arc::new(Mutex::new(proto::KeyState::default())),
        }
    }

    async fn init(&mut self, config: Self::Config) {
        // Checked here rather than in new(), so a missing board stops startup
        // cleanly (#68).
        if !Path::new("/sys/class/i2c-adapter/i2c-1/1-0020").exists() {
            panic!("{}", PeckError::MissingDevice);
        };
        let sender = self.state_sender.clone();
        let last_state = self.last_state.clone();

        // Open the lines before spawning the task, so a failure stops startup (#68).
        let mut int_chip = Chip::new(&config.interrupt_chip)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioChipError {
                    dev: config.interrupt_chip.clone(),
                }
                .into(),
            })
            .unwrap();
        let int_line = int_chip
            .get_line(config.interrupt_offset.clone())
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioLineReqError {
                    dev: config.interrupt_chip.clone(),
                    lines: vec![config.interrupt_offset],
                }
                .into(),
            })
            .unwrap();
        let mut interrupt = AsyncLineEventHandle::new(
            int_line
                .events(
                    LineRequestFlags::INPUT,
                    EventRequestFlags::BOTH_EDGES,
                    "finchboard interrupt",
                )
                .map_err(|_e| DecideError::Component {
                    source: PeckError::GpioFlagReqError {
                        lines: vec![config.interrupt_offset],
                        flag: "INPUT".to_string(),
                    }
                    .into(),
                })
                .unwrap(),
        )
        .map_err(|_e| DecideError::Component {
            source: PeckError::GpioAsyncLineError {
                line: config.interrupt_offset,
            }
            .into(),
        })
        .unwrap();

        let mut dev_chip = Chip::new(&config.device_chip)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioChipError {
                    dev: config.device_chip.clone(),
                }
                .into(),
            })
            .unwrap();
        // All the beam lines in one request, left then right, so that each
        // interrupt reads the PCF8575 once and samples both sides together (#55).
        let beam_offsets: Vec<u32> = config
            .left_offsets
            .iter()
            .chain(&config.right_offsets)
            .copied()
            .collect();
        let n_left = config.left_offsets.len();
        let beam_handles: MultiLineHandle = dev_chip
            .get_lines(&beam_offsets)
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioLineReqError {
                    dev: config.device_chip.clone(),
                    lines: beam_offsets.clone(),
                }
                .into(),
            })
            .unwrap()
            .request(
                LineRequestFlags::INPUT,
                &vec![0; beam_offsets.len()],
                "beam_breaks",
            )
            .map_err(|_e| DecideError::Component {
                source: PeckError::GpioFlagReqError {
                    lines: beam_offsets.clone(),
                    flag: "INPUT".to_string(),
                }
                .into(),
            })
            .unwrap();

        self.task_handle = Some(tokio::spawn(async move {
            // Reads all the beams once, records the state, and publishes it if it
            // changed. The interrupt line also falls for the PCF8575's other inputs,
            // and for the rangefinder if JP2 is bridged (#50).
            let read_beams = || {
                let values = retry("finchboard key read", || beam_handles.get_values())
                    .map_err(|_e: gpio_cdev::Error| DecideError::Component {
                        source: PeckError::GpioLineGetError.into(),
                    })
                    .unwrap();
                let (left_vals, right_vals) = values.split_at(n_left);
                let state = finchboard_state(left_vals, right_vals);
                if record_state(&last_state, &state) {
                    tracing::info!(
                        "finchboard key interrupt - left key: {:?} - right key: {:?}",
                        left_vals,
                        right_vals
                    );
                    Self::send_state(&state, &sender);
                } else {
                    tracing::debug!(
                        "finchboard key interrupt - left key: {:?} - right key: {:?}, unchanged",
                        left_vals,
                        right_vals
                    );
                }
            };

            loop {
                match interrupt.next().await {
                    Some(event) => match event.unwrap().event_type() {
                        EventType::RisingEdge => continue,
                        EventType::FallingEdge => read_beams(),
                    },
                    None => {
                        tracing::error!("{FINCH_STREAM_ENDED}");
                        return;
                    }
                };
                // Let the line settle. Edges in this window aren't read as they come,
                // so chatter isn't published: a beak often breaks only one beam, with
                // its detector near threshold, unlike a finger, which breaks both.
                // A falling edge means an input changed since the last read, and the
                // PCF8575 holds ~INT low until the port is read again (or the input
                // changes back), so no further edge would come: read once more after
                // the window, or the change is lost and the key looks stuck.
                let Some(missed_change) = settle(&mut interrupt).await else {
                    tracing::error!("{FINCH_STREAM_ENDED}");
                    return;
                };
                if missed_change {
                    tracing::trace!("finchboard interrupt fell while settling; reading again");
                    read_beams();
                }
            }
        }));
        tracing::info!("finchboard peck keys initiated.");
    }

    fn change_state(&mut self, _state: Self::State) -> decide_protocol::Result<()> {
        tracing::error!("change state not implemented for finchboard peck keys.");
        Ok(())
    }

    fn set_parameters(&mut self, _params: Self::Params) -> decide_protocol::Result<()> {
        tracing::error!("change params not implemented for finchboard peck keys");
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        self.last_state.lock().unwrap().clone()
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {}
    }

    async fn shutdown(&mut self) {
        if let Some(task_handle) = self.task_handle.take() {
            task_handle.abort();
            match task_handle.await {
                Err(e) if e.is_cancelled() => {}
                // A panic, such as failing to open the hardware at startup (#37).
                Err(e) => tracing::error!("finchboard key task failed: {e}"),
                Ok(()) => tracing::warn!("finchboard key task had already stopped"),
            }
        }
    }
}

/// How long the keys wait for the interrupt line to settle after a read.
/// Tokio's timer rounds this up to its 1 ms resolution.
const DEBOUNCE: Duration = Duration::from_micros(20);

// An interrupt line's event stream ends only if its file descriptor closes. The
// keys can't be read after that, so their task logs it once and ends, like any
// other failure, instead of looping on the ended stream (#78).
const PECK_STREAM_ENDED: &str =
    "peck-key interrupt line's event stream ended; the keys are no longer read";
const FINCH_STREAM_ENDED: &str =
    "finchboard interrupt line's event stream ended; the keys are no longer read";

/// Waits for the interrupt line to settle: until `DEBOUNCE` passes with no edge.
/// Returns whether the line fell meanwhile, meaning an input changed since the last
/// read, or `None` if the event stream ended.
async fn settle<S>(interrupt: &mut S) -> Option<bool>
where
    S: Stream<Item = Result<LineEvent, gpio_cdev::Error>> + Unpin,
{
    let mut missed_change = false;
    loop {
        tokio::select! {
            event = interrupt.next() => match event {
                Some(Ok(event)) => missed_change |= event.event_type() == EventType::FallingEdge,
                Some(Err(_)) => {}
                None => return None,
            },
            _ = tokio::time::sleep(DEBOUNCE) => return Some(missed_change),
        }
    }
}

/// The finchboard keys' state from the beam-break lines of each side: a side is
/// pecked if any of its beams is broken (the beams are redundant).
fn finchboard_state(left_vals: &[u8], right_vals: &[u8]) -> proto::KeyState {
    proto::KeyState {
        peck_left: left_vals.iter().any(|&i| i == 1),
        peck_center: false,
        peck_right: right_vals.iter().any(|&i| i == 1),
    }
}

/// Stores `state` as the keys' last read state, for `get_state` (#53). Returns
/// whether it differs from the previous read, so that unchanged reads aren't
/// published (#50).
fn record_state(last_state: &Mutex<proto::KeyState>, state: &proto::KeyState) -> bool {
    let mut last = last_state.lock().unwrap();
    if *last == *state {
        false
    } else {
        *last = state.clone();
        true
    }
}

/// Configuration for the peckboard's keys (`PeckboardKeys`): one IR beam per key,
/// read through a PCF8575 GPIO expander that signals changes on an interrupt line.
#[derive(Deserialize, JsonSchema)]
pub struct PeckboardConfig {
    /// The GPIO chip of the BeagleBone line wired to the expander's interrupt, e.g.
    /// /dev/gpiochip2.
    interrupt_chip: String,
    /// The offset of the interrupt line on `interrupt_chip`, e.g. 25.
    interrupt_offset: u32,
    /// The expander's GPIO chip, e.g. /dev/gpiochip4.
    device_chip: String,
    /// The offsets of the right, center and left keys' lines on `device_chip`, in
    /// that order, e.g. [13, 14, 15].
    key_offsets: Vec<u32>,
    /// The offsets of the keys' IR emitter lines on `device_chip`, e.g. [9, 10, 11];
    /// they are turned on at startup and off at shutdown.
    ir_offsets: Vec<u32>,
}

/// Configuration for the finchboard's keys (`FinchboardKeys`): a left and a right
/// key with two IR beams each, read through a PCF8575 GPIO expander that signals
/// changes on an interrupt line.
#[derive(Deserialize, JsonSchema)]
pub struct FinchboardConfig {
    /// The GPIO chip of the BeagleBone line wired to the expander's interrupt, e.g.
    /// /dev/gpiochip2.
    interrupt_chip: String,
    /// The offset of the interrupt line on `interrupt_chip`, e.g. 25.
    interrupt_offset: u32,
    /// The expander's GPIO chip, e.g. /dev/gpiochip4.
    device_chip: String,
    /// The offsets of the left key's beam lines on `device_chip`, e.g. [12, 13].
    left_offsets: Vec<u32>,
    /// The offsets of the right key's beam lines on `device_chip`, e.g. [14, 15].
    right_offsets: Vec<u32>,
}

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

#[derive(Error, Debug)]
pub enum PeckError {
    #[error("gpio device not initiated, run ~/start_peck.sh first.")]
    MissingDevice,
    #[error("could not initialize gpio device {dev:?}")]
    GpioChipError { dev: String },
    #[error("could not request gpio lines {lines:?} on {dev:?}")]
    GpioLineReqError { lines: Vec<u32>, dev: String },
    #[error("could not set lines {lines:?} to mode {flag:?}")]
    GpioFlagReqError { lines: Vec<u32>, flag: String },
    #[error("could not get value of peck lines.")]
    GpioLineGetError,
    #[error("could not get async handle for gpio line {line:?}")]
    GpioAsyncLineError { line: u32 },
}

// A transfer to the PCF8575 occasionally fails while other devices share its I²C
// bus, then works again, so failed expander operations are retried before the task
// gives up (#74), as the rangefinder does (#48).
const EXPANDER_ATTEMPTS: u32 = 3;
const EXPANDER_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(10);

/// Runs an expander operation, trying again up to `EXPANDER_ATTEMPTS` times in all
/// if it fails, and returns the last error if every attempt fails. The wait between
/// attempts blocks the thread, but only after a failure.
fn retry<T>(
    what: &str,
    mut op: impl FnMut() -> Result<T, gpio_cdev::Error>,
) -> Result<T, gpio_cdev::Error> {
    let mut attempt = 1;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(e) if attempt < EXPANDER_ATTEMPTS => {
                tracing::warn!("{what} failed (attempt {attempt} of {EXPANDER_ATTEMPTS}): {e}");
                attempt += 1;
                std::thread::sleep(EXPANDER_RETRY_DELAY);
            }
            Err(e) => {
                tracing::error!("{what} failed {EXPANDER_ATTEMPTS} times: {e}");
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Before #78, an ended stream kept the settling loop spinning.
    #[tokio::test]
    async fn settling_stops_when_the_event_stream_ends() {
        let mut ended = futures::stream::empty::<Result<LineEvent, gpio_cdev::Error>>();
        let settled = tokio::time::timeout(Duration::from_secs(1), settle(&mut ended)).await;
        assert_eq!(settled.expect("settling did not stop"), None);
    }

    #[tokio::test]
    async fn settling_waits_out_a_quiet_line() {
        let mut quiet = futures::stream::pending::<Result<LineEvent, gpio_cdev::Error>>();
        let settled = tokio::time::timeout(Duration::from_secs(1), settle(&mut quiet)).await;
        assert_eq!(settled.expect("settling did not stop"), Some(false));
    }

    fn nack() -> gpio_cdev::Error {
        std::io::Error::from_raw_os_error(121).into()
    }

    #[test]
    fn retry_recovers_from_failed_attempts() {
        let mut calls = 0;
        let result = retry("test", || {
            calls += 1;
            if calls < EXPANDER_ATTEMPTS {
                Err(nack())
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), EXPANDER_ATTEMPTS);
    }

    #[test]
    fn retry_gives_up_after_the_last_attempt() {
        let mut calls = 0;
        let result: Result<(), _> = retry("test", || {
            calls += 1;
            Err(nack())
        });
        assert!(result.is_err());
        assert_eq!(calls, EXPANDER_ATTEMPTS);
    }

    fn keys(left: bool, center: bool, right: bool) -> proto::KeyState {
        proto::KeyState {
            peck_left: left,
            peck_center: center,
            peck_right: right,
        }
    }

    #[test]
    fn record_state_reports_only_changes() {
        let last = Mutex::new(proto::KeyState::default());
        // keys start up, so an all-up read is not a change
        assert!(!record_state(&last, &keys(false, false, false)));
        assert!(record_state(&last, &keys(true, false, false)));
        assert!(!record_state(&last, &keys(true, false, false)));
        assert!(record_state(&last, &keys(true, false, true)));
        assert!(record_state(&last, &keys(false, false, false)));
        assert_eq!(*last.lock().unwrap(), keys(false, false, false));
    }

    #[test]
    fn record_state_keeps_the_last_read() {
        let last = Mutex::new(proto::KeyState::default());
        record_state(&last, &keys(false, true, false));
        assert_eq!(*last.lock().unwrap(), keys(false, true, false));
    }

    #[test]
    fn finchboard_state_is_any_beam_per_side() {
        let values = [1, 0, 0, 0];
        let (left, right) = values.split_at(2);
        assert_eq!(finchboard_state(left, right), keys(true, false, false));
        let values = [0, 0, 1, 1];
        let (left, right) = values.split_at(2);
        assert_eq!(finchboard_state(left, right), keys(false, false, true));
        let values = [0, 1, 1, 0];
        let (left, right) = values.split_at(2);
        assert_eq!(finchboard_state(left, right), keys(true, false, true));
        let values = [0, 0, 0, 0];
        let (left, right) = values.split_at(2);
        assert_eq!(finchboard_state(left, right), keys(false, false, false));
    }
}
