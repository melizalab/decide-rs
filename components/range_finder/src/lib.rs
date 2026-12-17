use schemars::JsonSchema;
use serde::Deserialize;
use thiserror::Error;

use async_trait::async_trait;
use atomic_wait::{wait, wake_all};
use decide_protocol::{error::DecideError, Component, StateSender};
use gpio_cdev::{Chip, LineHandle, LineRequestFlags};
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;
use tokio::{self, task::JoinHandle};

use hal::{delay, i2c};
use i2cdev::linux::LinuxI2CBus;
use linux_embedded_hal_async as hal;
use simple_moving_average::{NoSumSMA, SMA};
use vcnl4040::{LedCurrent, LedDutyCycle, ProximityIntegrationTime, Vcnl4040};
use vl53l4cd::Vl53l4cd;

/// Runs a sensor operation, trying again up to `I2C_ATTEMPTS` times in all if it
/// fails, and evaluates to the last error if every attempt fails. `$op` is a
/// future, created afresh for each attempt. (A macro rather than a function taking
/// an async closure, whose future `tokio::spawn` can't prove is `Send`.)
macro_rules! retry {
    ($what:expr, $op:expr) => {{
        let mut attempt = 1;
        loop {
            match $op.await {
                Ok(value) => break Ok(value),
                Err(e) if attempt < I2C_ATTEMPTS => {
                    tracing::warn!(
                        "rangefinder {} failed (attempt {attempt} of {I2C_ATTEMPTS}): {e:?}",
                        $what
                    );
                    attempt += 1;
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                Err(e) => {
                    tracing::error!("rangefinder {} failed {I2C_ATTEMPTS} times: {e:?}", $what);
                    break Err(e);
                }
            }
        }
    }};
}

pub struct TofSensor {
    polling: Arc<AtomicU32>,
    blocking: Arc<AtomicBool>,
    range: Arc<[AtomicU16; 2]>,
    state_sender: StateSender,
    task: Option<JoinHandle<()>>,
    enabled: bool,
    /// The sensor's XSHUT line, if the configuration names it: high while the
    /// sensor is in use, low to hold it in shutdown (#71).
    xshut: Option<LineHandle>,
}

pub struct Prox4040Sensor {
    polling: Arc<AtomicU32>,
    blocking: Arc<AtomicBool>,
    range: Arc<[AtomicU16; 2]>,
    state_sender: StateSender,
    task: Option<JoinHandle<()>>,
}

#[async_trait]
impl Component for TofSensor {
    type State = proto::TofState;
    type Params = proto::TofParams;
    type Config = TofConfig;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/TofState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/TofParams";

    fn new(config: Self::Config, state_sender: StateSender) -> Self {
        TofSensor {
            polling: Arc::new(AtomicU32::new(initial_polling(
                config.enabled && config.polling,
            ))),
            blocking: Arc::new(AtomicBool::new(false)),
            range: Arc::new([
                AtomicU16::new(config.min_range),
                AtomicU16::new(config.max_range),
            ]),
            state_sender,
            task: None,
            enabled: config.enabled,
            xshut: None,
        }
    }

    async fn init(&mut self, config: Self::Config) {
        let sender = self.state_sender.clone();

        let obj_range = Arc::clone(&self.range);
        let obj_polling = Arc::clone(&self.polling);
        let obj_blocking = Arc::clone(&self.blocking);

        // Take the XSHUT line first: high brings the sensor out of shutdown, low holds
        // a disabled sensor there.
        if let Some(xshut) = &config.xshut {
            let handle = request_xshut(xshut, config.enabled)
                .map_err(|_e| DecideError::Component {
                    source: TofError::InvalidFs {
                        path: format!("{} line {}", xshut.chip, xshut.line),
                    }
                    .into(),
                })
                .unwrap();
            self.xshut = Some(handle);
            tracing::info!(
                "rangefinder vl53l4cd XSHUT ({} line {}) set {}",
                xshut.chip,
                xshut.line,
                if config.enabled { "high" } else { "low" }
            );
            if config.enabled {
                tokio::time::sleep(XSHUT_BOOT).await;
            }
        }
        if !config.enabled {
            tracing::info!(
                "rangefinder vl53l4cd disabled in the configuration{}",
                if config.xshut.is_some() {
                    "; held in shutdown"
                } else {
                    ""
                }
            );
            return;
        }

        // Open and set up the sensor before spawning the task, so a failure stops startup (#68).
        let dev = i2c::LinuxI2c::new(
            LinuxI2CBus::new(config.i2c_bus.clone())
                .map_err(|_e| DecideError::Component {
                    source: TofError::InvalidFs {
                        path: config.i2c_bus.clone(),
                    }
                    .into(),
                })
                .unwrap(),
        );
        let mut sensor = Vl53l4cd::new(dev, delay::LinuxDelay, vl53l4cd::wait::Poll);
        let range = obj_range
            .iter()
            .map(|r| r.load(Ordering::Relaxed))
            .collect::<Vec<u16>>();
        let timing = vec![config.budget.clamp(10, 200), config.interval];

        retry!("vl53l4cd init", async { sensor.init().await })
            .map_err(|_e| DecideError::Component {
                source: TofError::I2CError {
                    tag: "init".to_string(),
                }
                .into(),
            })
            .unwrap();
        retry!("vl53l4cd set_range_timing", async {
            sensor.set_range_timing(timing[0], timing[1]).await
        })
        .map_err(|_e| DecideError::Component {
            source: TofError::I2CError {
                tag: "set_range_timing".to_string(),
            }
            .into(),
        })
        .unwrap();
        let trip_handle = tokio::spawn(async move {
            let mut rolling_range = NoSumSMA::<_, u16, 5>::new();
            let mut mean_range: u16;
            let mut errors = ErrorCount::default();
            // Ranging is stopped whenever polling is off, so the sensor is idle when
            // the task exits.
            while wait_for_polling(&obj_polling) {
                // Stop before trying again, in case the sensor started ranging and a
                // later transfer failed.
                retry!("vl53l4cd start_ranging", async {
                    let started = sensor.start_ranging().await;
                    if started.is_err() {
                        let _ = sensor.stop_ranging().await;
                    }
                    started
                })
                .unwrap();
                'measure: while obj_polling.load(Ordering::Acquire) == POLLING_ON {
                    match sensor.measure().await {
                        Err(e) => {
                            tracing::warn!("rangefinder vl53l4cd measurement failed: {e:?}");
                            if errors.exceeded() {
                                panic!("{}", &TofError::MeasureError);
                            }
                            continue 'measure;
                        }
                        Ok(measure) => {
                            errors.reset();
                            if measure.is_valid() {
                                rolling_range.add_sample(measure.distance);
                                mean_range = rolling_range.get_average();
                                if let Some(blocking) =
                                    update_blocking(&obj_blocking, mean_range, &range)
                                {
                                    Self::send_state(
                                        &Self::State {
                                            polling: true,
                                            blocking,
                                        },
                                        &sender,
                                    );
                                }
                            }
                        }
                    }
                }
                if let Err(e) = sensor.stop_ranging().await {
                    tracing::error!("rangefinder vl53l4cd could not stop ranging: {e:?}");
                }
                // The last reading is stale once polling stops.
                obj_blocking.store(false, Ordering::Release);
                rolling_range = NoSumSMA::new();
            }
            tracing::debug!("rangefinder vl53l4cd task stopped");
        });
        self.task = Some(trip_handle);
        tracing::info!("rangefinder vl53l4cd initiated.");
    }

    fn change_state(&mut self, state: Self::State) -> decide_protocol::Result<()> {
        let polling = requested_polling(self.enabled, state.polling)
            .map_err(|e| DecideError::Component { source: e.into() })?;
        self.polling.store(polling, Ordering::Release);
        wake_all(self.polling.as_ref());
        Ok(())
    }

    fn set_parameters(&mut self, _params: Self::Params) -> decide_protocol::Result<()> {
        tracing::error!("rangefinder vl53l4cd params is empty.");
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        reported_state(&self.polling, &self.blocking)
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {}
    }

    async fn shutdown(&mut self) {
        if let Some(task) = self.task.take() {
            stop_task("vl53l4cd", &self.polling, task).await;
        }
        // Leave the sensor in shutdown, with its emitter off. The expander keeps the
        // line low after the controller exits.
        if let Some(xshut) = self.xshut.take() {
            match xshut.set_value(0) {
                Ok(()) => tracing::debug!("rangefinder vl53l4cd XSHUT set low"),
                Err(e) => tracing::error!("rangefinder vl53l4cd could not set XSHUT low: {e}"),
            }
        }
    }
}

#[async_trait]
impl Component for Prox4040Sensor {
    type State = proto::TofState;
    type Params = proto::TofParams;
    type Config = Prox4040Config;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/TofState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/TofParams";

    fn new(config: Self::Config, state_sender: StateSender) -> Self {
        if config.budget.is_some() || config.interval.is_some() {
            tracing::warn!(
                "budget and interval set the VL53L4CD's timing; the VCNL4040 ignores them"
            );
        }
        Prox4040Sensor {
            polling: Arc::new(AtomicU32::new(initial_polling(config.polling))),
            blocking: Arc::new(AtomicBool::new(false)),
            range: Arc::new([
                AtomicU16::new(config.min_range),
                AtomicU16::new(config.max_range),
            ]),
            state_sender,
            task: None,
        }
    }

    async fn init(&mut self, config: Self::Config) {
        let sender = self.state_sender.clone();

        let obj_range = Arc::clone(&self.range);
        let obj_polling = Arc::clone(&self.polling);
        let obj_blocking = Arc::clone(&self.blocking);

        // Open and set up the sensor before spawning the task, so a failure stops startup (#68).
        let dev = i2c::LinuxI2c::new(
            LinuxI2CBus::new(config.i2c_bus.clone())
                .map_err(|_e| DecideError::Component {
                    source: TofError::InvalidFs {
                        path: config.i2c_bus.clone(),
                    }
                    .into(),
                })
                .unwrap(),
        );
        let mut sensor = Vcnl4040::new(dev);

        let range = obj_range
            .iter()
            .map(|r| r.load(Ordering::Relaxed))
            .collect::<Vec<u16>>();

        retry!("vcnl4040 init", async { sensor.init(false).await })
            .map_err(|_e| DecideError::Component {
                source: TofError::I2CError {
                    tag: "init".to_string(),
                }
                .into(),
            })
            .unwrap();
        retry!("vcnl4040 enable_proximity", async {
            sensor.enable_proximity(true).await
        })
        .map_err(|_e| DecideError::Component {
            source: TofError::I2CError {
                tag: "init".to_string(),
            }
            .into(),
        })
        .unwrap();

        retry!("vcnl4040 set_proximity_led_current", async {
            sensor
                .set_proximity_led_current(LedCurrent::Current100mA)
                .await
        })
        .map_err(|_e| DecideError::Component {
            source: TofError::I2CError {
                tag: "set current".to_string(),
            }
            .into(),
        })
        .unwrap();
        retry!("vcnl4040 set_proximity_led_duty_cycle", async {
            sensor
                .set_proximity_led_duty_cycle(LedDutyCycle::Duty1_160)
                .await
        })
        .map_err(|_e| DecideError::Component {
            source: TofError::I2CError {
                tag: "set duty cycle".to_string(),
            }
            .into(),
        })
        .unwrap();
        retry!("vcnl4040 set_proximity_integration_time", async {
            sensor
                .set_proximity_integration_time(ProximityIntegrationTime::Time2T)
                .await
        })
        .map_err(|_e| DecideError::Component {
            source: TofError::I2CError {
                tag: "set integration time".to_string(),
            }
            .into(),
        })
        .unwrap();

        let trip_handle = tokio::spawn(async move {
            let mut rolling_range = NoSumSMA::<_, u16, 5>::new();
            let mut mean_range: u16;
            let mut errors = ErrorCount::default();

            while wait_for_polling(&obj_polling) {
                while obj_polling.load(Ordering::Acquire) == POLLING_ON {
                    let distance = match sensor.get_proximity().await {
                        Ok(distance) => {
                            errors.reset();
                            distance
                        }
                        Err(e) => {
                            tracing::warn!("rangefinder vcnl4040 measurement failed: {e:?}");
                            if errors.exceeded() {
                                panic!("{}", &TofError::MeasureError);
                            }
                            continue;
                        }
                    };
                    rolling_range.add_sample(distance);
                    mean_range = rolling_range.get_average();
                    if let Some(blocking) = update_blocking(&obj_blocking, mean_range, &range) {
                        Self::send_state(
                            &Self::State {
                                polling: true,
                                blocking,
                            },
                            &sender,
                        );
                    }
                }
                // The last reading is stale once polling stops.
                obj_blocking.store(false, Ordering::Release);
                rolling_range = NoSumSMA::new();
            }
            // Stop the proximity measurements, and with them the IR LED's pulses.
            if let Err(e) = sensor.enable_proximity(false).await {
                tracing::error!("rangefinder vcnl4040 could not disable proximity: {e:?}");
            }
            tracing::debug!("rangefinder vcnl4040 task stopped");
        });
        self.task = Some(trip_handle);
        tracing::info!("rangefinder vcnl4040 initiated.");
    }

    fn change_state(&mut self, state: Self::State) -> decide_protocol::Result<()> {
        let polling = if state.polling {
            POLLING_ON
        } else {
            POLLING_OFF
        };
        self.polling.store(polling, Ordering::Release);
        // block_on(
        //     Self::send_state(&Self::State { polling: true, blocking: false }, &self.state_sender.clone())
        // );
        wake_all(self.polling.as_ref());
        Ok(())
    }

    fn set_parameters(&mut self, _params: Self::Params) -> decide_protocol::Result<()> {
        tracing::error!("rangefinder vcnl4040 params is empty.");
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        reported_state(&self.polling, &self.blocking)
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {}
    }

    async fn shutdown(&mut self) {
        if let Some(task) = self.task.take() {
            stop_task("vcnl4040", &self.polling, task).await;
        }
    }
}

// Values of `polling`. The sensor task waits while it is POLLING_OFF; shutdown sets
// POLLING_STOP, which no client can set, so the task exits whatever state it was in.
const POLLING_OFF: u32 = 0;
const POLLING_ON: u32 = 1;
const POLLING_STOP: u32 = 2;

// The VL53L4CD boots within 1.2 ms of XSHUT going high (tBOOT in the datasheet).
const XSHUT_BOOT: Duration = Duration::from_millis(2);

// Longer than a VL53L4CD measurement at the largest timing budget (200 ms).
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

// A sensor occasionally fails to acknowledge a single transfer and then carries on
// normally, so failed I2C operations are retried before the task gives up.
const I2C_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(10);
// Consecutive failed measurements before the task gives up.
const MAX_CONSECUTIVE_ERRORS: u8 = 20;

/// Counts consecutive failed measurements. Any successful read resets the count,
/// whether or not the measurement is valid.
#[derive(Default)]
struct ErrorCount(u8);

impl ErrorCount {
    fn reset(&mut self) {
        self.0 = 0;
    }

    /// Records a failure, and returns true once more than `MAX_CONSECUTIVE_ERRORS`
    /// have failed in a row.
    fn exceeded(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 > MAX_CONSECUTIVE_ERRORS
    }
}

/// Updates `blocking` from the moving average of the range, and returns the new
/// value if it changed. The beam is blocked when the average is strictly inside
/// `range` and clear when it is strictly outside; at either limit it stays as it was.
/// `blocking` is shared with `get_state`, which used to report it as always false
/// (#46).
fn update_blocking(blocking: &AtomicBool, mean_range: u16, range: &[u16]) -> Option<bool> {
    let was_blocking = blocking.load(Ordering::Acquire);
    let inside = mean_range > range[0] && mean_range < range[1];
    let outside = mean_range < range[0] || mean_range > range[1];
    let now_blocking = if inside && !was_blocking {
        true
    } else if outside && was_blocking {
        false
    } else {
        return None;
    };
    blocking.store(now_blocking, Ordering::Release);
    tracing::info!(
        "rangefinder {}!",
        if now_blocking { "blocked" } else { "unblocked" }
    );
    Some(now_blocking)
}

/// Blocks while polling is off. Returns true when polling is on, and false once
/// shutdown has begun.
///
/// This blocks the runtime thread it runs on, as the sensor tasks always have; an
/// async wait belongs with the component rework (#28).
fn wait_for_polling(polling: &AtomicU32) -> bool {
    loop {
        match polling.load(Ordering::Acquire) {
            // returns at once if polling has changed since the load
            POLLING_OFF => wait(polling, POLLING_OFF),
            POLLING_ON => return true,
            _ => return false,
        }
    }
}

/// Tells a sensor task to stop and waits for it to exit.
///
/// The task can't be cancelled with `abort()` alone: while polling is off it is
/// blocked in a futex wait, and the VCNL4040's I2C reads block without yielding.
/// So it is asked to stop and given time to finish (#33).
async fn stop_task(sensor: &str, polling: &AtomicU32, mut task: JoinHandle<()>) {
    polling.store(POLLING_STOP, Ordering::Release);
    wake_all(polling);
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut task).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::error!("rangefinder {sensor} task failed: {e}"),
        Err(_) => {
            task.abort();
            tracing::error!(
                "rangefinder {sensor} task did not stop within {SHUTDOWN_TIMEOUT:?}; the sensor may still be measuring"
            );
        }
    }
}

/// Requests the XSHUT line as an output, high if the sensor is enabled and low to
/// hold it in shutdown. An `active_low` line is inverted by the kernel, so values
/// set on the handle are always the XSHUT pin's.
fn request_xshut(xshut: &GpioLine, enabled: bool) -> Result<LineHandle, gpio_cdev::Error> {
    Chip::new(&xshut.chip)?.get_line(xshut.line)?.request(
        xshut.flags(),
        enabled as u8,
        "decide-rs vl53l4cd xshut",
    )
}

/// The value of `polling` a client's state change asks for. A disabled sensor can
/// only stay off.
fn requested_polling(enabled: bool, polling: bool) -> Result<u32, TofError> {
    match (enabled, polling) {
        (false, true) => Err(TofError::Disabled),
        (_, true) => Ok(POLLING_ON),
        (_, false) => Ok(POLLING_OFF),
    }
}

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

/// Configuration for the VL53L4CD (`TofSensor`).
#[derive(Deserialize, JsonSchema)]
pub struct TofConfig {
    /// The I²C bus the sensor is on, e.g. /dev/i2c-2.
    i2c_bus: String,
    /// The ranging timing budget in ms, clamped to 10-200.
    budget: u32,
    /// The inter-measurement period in ms; 0 ranges continuously.
    interval: u32,
    /// The beam counts as blocked while the moving average of the distance, in mm,
    /// is strictly between `min_range` and `max_range`, and as clear once it is
    /// outside them.
    min_range: u16,
    /// The upper limit for the distance, in mm; see `min_range`.
    max_range: u16,
    /// Whether the sensor starts polling when the controller starts (#52). Clients
    /// turn polling on and off with a state change. Defaults to true, which
    /// py_crust's rangefinder experiments rely on.
    #[serde(default = "polling_default")]
    polling: bool,
    /// The GPIO line wired to the sensor's XSHUT pin, which holds it in shutdown
    /// while low (#71). The controller sets it high at startup and low when it
    /// stops, so the sensor doesn't show in i2cdetect after that until the line is
    /// set high again. On a finchboard it is the expander's line 2; leave it out
    /// for a breakout, which pulls XSHUT high itself. Set `active_low` if the line
    /// drives XSHUT through an inverter.
    #[serde(default)]
    xshut: Option<GpioLine>,
    /// Whether the sensor is used. If false, the controller skips its setup and
    /// holds it in shutdown through `xshut`, if given; the component stays, so
    /// clients can find it, but reports not polling and refuses to start. Defaults
    /// to true.
    #[serde(default = "enabled_default")]
    enabled: bool,
}

/// A GPIO line, e.g. `{chip: /dev/gpiochip4, line: 2}`.
#[derive(Deserialize, JsonSchema)]
pub struct GpioLine {
    /// The GPIO chip, e.g. /dev/gpiochip4.
    chip: String,
    /// The line's offset on the chip.
    line: u32,
    /// Whether the line is inverted on its way to the pin it drives, e.g. by a
    /// transistor, so the line is low when the pin is high. Defaults to false.
    #[serde(default)]
    active_low: bool,
}

impl GpioLine {
    /// The request flags for driving the line as an output.
    fn flags(&self) -> LineRequestFlags {
        if self.active_low {
            LineRequestFlags::OUTPUT | LineRequestFlags::ACTIVE_LOW
        } else {
            LineRequestFlags::OUTPUT
        }
    }
}

/// Configuration for the VCNL4040 (`Prox4040Sensor`).
#[derive(Deserialize, JsonSchema)]
pub struct Prox4040Config {
    /// The I²C bus the sensor is on, e.g. /dev/i2c-1.
    i2c_bus: String,
    /// As for the VL53L4CD, the beam counts as blocked while the moving average is
    /// strictly between `min_range` and `max_range`, but in the sensor's proximity
    /// counts, which rise as an object comes closer.
    min_range: u16,
    /// The upper limit, in proximity counts; see `min_range`.
    max_range: u16,
    /// Whether the sensor starts polling when the controller starts. Clients turn
    /// polling on and off with a state change. Defaults to true.
    #[serde(default = "polling_default")]
    polling: bool,
    /// Accepted but unused: before #47 the VCNL4040 shared the VL53L4CD's
    /// configuration, which required it, so existing configurations have it.
    budget: Option<u32>,
    /// Accepted but unused, like `budget`.
    interval: Option<u32>,
}

fn polling_default() -> bool {
    true
}

fn enabled_default() -> bool {
    true
}

/// The value `polling` starts at, from the configuration.
fn initial_polling(polling: bool) -> u32 {
    if polling {
        POLLING_ON
    } else {
        POLLING_OFF
    }
}

/// The state a rangefinder reports. `blocking` counts only while polling is on: the
/// task clears it after it stops, but not until its current measurement ends, so
/// just after a client turns polling off it can still be set (#60).
fn reported_state(polling: &AtomicU32, blocking: &AtomicBool) -> proto::TofState {
    let polling = polling.load(Ordering::Relaxed) == POLLING_ON;
    proto::TofState {
        polling,
        blocking: polling && blocking.load(Ordering::Relaxed),
    }
}

#[derive(Error, Debug)]
pub enum TofError {
    #[error("could not access file {path:?}")]
    InvalidFs { path: String },
    #[error("error accessing I2C device for {tag:?}")]
    I2CError { tag: String },
    #[error("too many consecutive failed measurements from device.")]
    MeasureError,
    #[error("the rangefinder is disabled in the configuration (enabled: false)")]
    Disabled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn reports_blocking_only_while_polling() {
        let blocking = AtomicBool::new(true);
        let state = reported_state(&AtomicU32::new(POLLING_ON), &blocking);
        assert!(state.polling && state.blocking);
        // polling turned off, before the task has cleared blocking
        let state = reported_state(&AtomicU32::new(POLLING_OFF), &blocking);
        assert!(!state.polling && !state.blocking);
    }

    /// Spawns a stand-in for a sensor task: it waits like the real tasks, "measures"
    /// while polling is on, and records when it exits.
    fn spawn_sensor_task(polling: &Arc<AtomicU32>) -> (JoinHandle<()>, Arc<AtomicBool>) {
        let polling = Arc::clone(polling);
        let exited = Arc::new(AtomicBool::new(false));
        let task_exited = Arc::clone(&exited);
        let task = tokio::spawn(async move {
            while wait_for_polling(&polling) {
                while polling.load(Ordering::Acquire) == POLLING_ON {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            task_exited.store(true, Ordering::Release);
        });
        (task, exited)
    }

    async fn assert_stops_promptly(polling: &Arc<AtomicU32>) {
        let (task, exited) = spawn_sensor_task(polling);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let start = Instant::now();
        stop_task("test", polling, task).await;
        let stopped = exited.load(Ordering::Acquire);
        if !stopped {
            // A task left in the futex wait holds its runtime thread, and dropping the
            // runtime would wait for it forever: wake it so the test fails, not hangs.
            wake_all(polling.as_ref());
        }
        assert!(stopped, "task did not exit");
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    // The case in #33: before the fix, shutdown never returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stops_while_polling_is_off() {
        assert_stops_promptly(&Arc::new(AtomicU32::new(POLLING_OFF))).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stops_while_polling_is_on() {
        assert_stops_promptly(&Arc::new(AtomicU32::new(POLLING_ON))).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turning_polling_on_wakes_the_task() {
        let polling = Arc::new(AtomicU32::new(POLLING_OFF));
        let waiter = Arc::clone(&polling);
        let woken = tokio::task::spawn_blocking(move || wait_for_polling(&waiter));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!woken.is_finished());
        polling.store(POLLING_ON, Ordering::Release);
        wake_all(polling.as_ref());
        let on = tokio::time::timeout(Duration::from_secs(1), woken).await;
        assert!(matches!(on, Ok(Ok(true))));
    }

    #[tokio::test]
    async fn retry_recovers_from_failed_attempts() {
        let mut calls = 0;
        let result: Result<u32, &str> = retry!("test", async {
            calls += 1;
            if calls < I2C_ATTEMPTS {
                Err("nack")
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result, Ok(I2C_ATTEMPTS));
    }

    #[tokio::test]
    async fn retry_gives_up_after_the_last_attempt() {
        let mut calls = 0;
        let result: Result<(), &str> = retry!("test", async {
            calls += 1;
            Err("nack")
        });
        assert_eq!(result, Err("nack"));
        assert_eq!(calls, I2C_ATTEMPTS);
    }

    #[test]
    fn error_count_is_exceeded_after_the_maximum() {
        let mut errors = ErrorCount::default();
        for _ in 0..MAX_CONSECUTIVE_ERRORS {
            assert!(!errors.exceeded());
        }
        assert!(errors.exceeded());
    }

    // Failures separated by successful reads never add up to the limit. Before, only
    // a valid measurement reset the count.
    #[test]
    fn successful_reads_reset_the_error_count() {
        let mut errors = ErrorCount::default();
        for _ in 0..3 {
            for _ in 0..MAX_CONSECUTIVE_ERRORS {
                assert!(!errors.exceeded());
            }
            errors.reset();
        }
    }

    // The shared flag follows the beam, so get_state reports it (#46).
    #[test]
    fn update_blocking_sets_the_shared_flag() {
        let blocking = AtomicBool::new(false);
        let range = [20, 180];
        assert_eq!(update_blocking(&blocking, 300, &range), None);
        assert_eq!(update_blocking(&blocking, 100, &range), Some(true));
        assert!(blocking.load(Ordering::Acquire));
        assert_eq!(update_blocking(&blocking, 90, &range), None);
        assert_eq!(update_blocking(&blocking, 200, &range), Some(false));
        assert!(!blocking.load(Ordering::Acquire));
    }

    // At either limit the beam keeps its last state.
    #[test]
    fn update_blocking_holds_at_the_limits() {
        let blocking = AtomicBool::new(false);
        let range = [20, 180];
        assert_eq!(update_blocking(&blocking, 20, &range), None);
        assert_eq!(update_blocking(&blocking, 180, &range), None);
        assert!(!blocking.load(Ordering::Acquire));
        blocking.store(true, Ordering::Release);
        assert_eq!(update_blocking(&blocking, 20, &range), None);
        assert_eq!(update_blocking(&blocking, 180, &range), None);
        assert!(blocking.load(Ordering::Acquire));
    }

    fn config<T: serde::de::DeserializeOwned>(yaml: &str) -> T {
        serde_yaml::from_str(yaml).unwrap()
    }

    const VL53L4CD_CONFIG: &str = "
i2c_bus: /dev/i2c-1
budget: 50
interval: 0
min_range: 20
max_range: 180
";

    // Existing configurations keep polling from startup (#52).
    #[test]
    fn polling_starts_on_by_default() {
        let tof: TofConfig = config(VL53L4CD_CONFIG);
        assert_eq!(initial_polling(tof.polling), POLLING_ON);
    }

    #[test]
    fn polling_can_start_off() {
        let off: TofConfig = config(&format!("{VL53L4CD_CONFIG}polling: false\n"));
        assert_eq!(initial_polling(off.polling), POLLING_OFF);
        let on: TofConfig = config(&format!("{VL53L4CD_CONFIG}polling: true\n"));
        assert_eq!(initial_polling(on.polling), POLLING_ON);
    }

    // py_crust's sample entry for the VCNL4040 (#47).
    const VCNL4040_CONFIG: &str = "
i2c_bus: /dev/i2c-1
min_range: 20
max_range: 180
";

    #[test]
    fn vcnl4040_needs_no_timing() {
        let prox: Prox4040Config = config(VCNL4040_CONFIG);
        assert_eq!(initial_polling(prox.polling), POLLING_ON);
        assert!(prox.budget.is_none() && prox.interval.is_none());
    }

    // Configurations written before #47 have the VL53L4CD's timing.
    #[test]
    fn vcnl4040_accepts_old_configs() {
        let prox: Prox4040Config = config(VL53L4CD_CONFIG);
        assert_eq!(prox.budget, Some(50));
    }

    #[test]
    fn xshut_is_optional_and_the_sensor_enabled_by_default() {
        let tof: TofConfig = config(VL53L4CD_CONFIG);
        assert!(tof.xshut.is_none());
        assert!(tof.enabled);
    }

    #[test]
    fn xshut_names_a_gpio_line() {
        let tof: TofConfig = config(&format!(
            "{VL53L4CD_CONFIG}xshut: {{chip: /dev/gpiochip4, line: 2}}\n"
        ));
        let xshut = tof.xshut.unwrap();
        assert_eq!(xshut.chip, "/dev/gpiochip4");
        assert_eq!(xshut.line, 2);
        assert!(!xshut.active_low);
        assert_eq!(xshut.flags().bits(), LineRequestFlags::OUTPUT.bits());
    }

    // A board that drives XSHUT through an inverter, so the sensor stays in shutdown
    // until the controller starts it.
    #[test]
    fn xshut_can_be_active_low() {
        let tof: TofConfig = config(&format!(
            "{VL53L4CD_CONFIG}xshut: {{chip: /dev/gpiochip4, line: 2, active_low: true}}\n"
        ));
        assert_eq!(
            tof.xshut.unwrap().flags().bits(),
            (LineRequestFlags::OUTPUT | LineRequestFlags::ACTIVE_LOW).bits()
        );
    }

    // A disabled sensor never starts polling, whatever `polling` says, and a client
    // can't turn it on (#71).
    #[test]
    fn a_disabled_sensor_stays_off() {
        let tof: TofConfig = config(&format!("{VL53L4CD_CONFIG}enabled: false\n"));
        assert!(!tof.enabled);
        assert_eq!(initial_polling(tof.enabled && tof.polling), POLLING_OFF);
        assert!(matches!(
            requested_polling(false, true),
            Err(TofError::Disabled)
        ));
        assert_eq!(requested_polling(false, false).unwrap(), POLLING_OFF);
        assert_eq!(requested_polling(true, true).unwrap(), POLLING_ON);
    }

    #[test]
    fn vl53l4cd_still_needs_timing() {
        let result: Result<TofConfig, _> = serde_yaml::from_str(VCNL4040_CONFIG);
        assert!(result.is_err());
    }
}
