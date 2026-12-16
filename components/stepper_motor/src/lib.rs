use async_trait::async_trait;
use decide_protocol::{error::DecideError, Component, StateSender};
use futures::stream::StreamExt;
use gpio_cdev::{
    AsyncLineEventHandle, Chip, EventRequestFlags, EventType, LineRequestFlags, MultiLineHandle,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use thiserror::Error;
use tokio::{
    self,
    sync::mpsc,
    time::{Duration, Instant},
};

pub struct StepperMotor {
    running: Arc<AtomicBool>,
    direction: Arc<AtomicBool>,
    timeout_ms: Arc<AtomicU64>,
    state_sender: StateSender,
    pwm_chip: &'static str,
    req_sender: Option<mpsc::Sender<[bool; 2]>>, // communication between the state_change function and motor thread
    shutdown: Option<(tokio::task::JoinHandle<()>, mpsc::Sender<bool>)>,
}

#[async_trait]
impl Component for StepperMotor {
    type State = proto::SmState;
    type Params = proto::SmParams;
    type Config = Config;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/SmState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/SmParams";

    fn new(_config: Self::Config, state_sender: StateSender) -> Self {
        use std::path::Path;

        // This is a mess
        let chip_address: &str = if Path::new("/sys/class/pwm/pwmchip5").exists() {
            "pwmchip5"
        } else {
            "pwmchip0"
        };
        StepperMotor {
            running: Arc::new(AtomicBool::new(false)),
            direction: Arc::new(AtomicBool::new(true)),
            timeout_ms: Arc::new(AtomicU64::new(4000)),
            state_sender,
            pwm_chip: chip_address,
            req_sender: None,
            shutdown: None,
        }
    }

    async fn init(&mut self, config: Self::Config) {
        // Export and enable the PWM channels here rather than in new(), so a failure
        // stops startup cleanly (#68).
        for pwm_address in Self::PWM_CHANNELS {
            if !std::path::Path::new(&format!(
                "/sys/class/pwm/{}/pwm{}",
                self.pwm_chip, pwm_address
            ))
            .exists()
            {
                let export_loc = format!("/sys/class/pwm/{}/export", self.pwm_chip);
                std::fs::write(export_loc.clone(), pwm_address)
                    .map_err(|e| DecideError::Component {
                        source: StepperMotorError::WriteError {
                            path: export_loc,
                            value: pwm_address.to_string(),
                            source: e,
                        }
                        .into(),
                    })
                    .unwrap()
            }
            let configs = vec!["period", "10000", "duty_cycle", "6500", "enable", "1"];
            for pair in configs.chunks(2) {
                let write_loc = format!(
                    "/sys/class/pwm/{}/pwm{}/{}",
                    self.pwm_chip, pwm_address, pair[0]
                );
                wait_until_writable(&write_loc, Self::EXPORT_TIMEOUT)
                    .and_then(|()| std::fs::write(&write_loc, pair[1]))
                    .map_err(|e| DecideError::Component {
                        source: StepperMotorError::WriteError {
                            path: write_loc,
                            value: pair[1].to_string(),
                            source: e,
                        }
                        .into(),
                    })
                    .unwrap()
            }
        }
        let (req_snd, mut req_rcv) = mpsc::channel(20);
        self.req_sender = Some(req_snd);
        let mut chip1 = Chip::new(config.chip1.clone())
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioChipError {
                    dev: config.chip1.clone(),
                }
                .into(),
            })
            .unwrap();
        let mut chip3 = Chip::new(config.chip3.clone())
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioChipError {
                    dev: config.chip3.clone(),
                }
                .into(),
            })
            .unwrap();
        let motor_1_handle = StepperMotor::request_lines(&mut chip1, &config.motor1_offsets);
        let motor_3_handle = StepperMotor::request_lines(&mut chip3, &config.motor3_offsets);
        let mut switch_14 = StepperMotor::request_asynclines(&mut chip1, config.switch_offsets[0]);
        let mut switch_15 = StepperMotor::request_asynclines(&mut chip1, config.switch_offsets[1]);

        let running = self.running.clone();
        let direction = self.direction.clone();
        let state_sender = self.state_sender.clone();
        let timeout_ms = Arc::clone(&self.timeout_ms);
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);
        let dt = config.dt;

        // Owns the coil lines, and turns the coils off however the task ends (#75).
        let stop = StopOnExit {
            coils: MotorLines {
                motor1: motor_1_handle,
                motor3: motor_3_handle,
            },
            running: running.clone(),
            direction: direction.clone(),
            sender: state_sender.clone(),
        };
        let motor_handle = tokio::spawn(async move {
            let stop = stop;
            let (motor_1_handle, motor_3_handle) = (&stop.coils.motor1, &stop.coils.motor3);
            let mut step = 0;
            // Nothing is sent on the shutdown channel: recv() returns None once
            // shutdown() drops the sender.
            'run: loop {
                // One of three things can trigger motor running: either the 2 switches, or client signal
                let mut state = tokio::select! {
                    _ = shutdown_rx.recv() => break 'run,
                    state = StepperMotor::poll_change(&mut switch_14, &mut switch_15, &mut req_rcv) => state,
                };

                if state.running {
                    tracing::debug!("stepper motor running!");
                    running.store(state.running, Ordering::Release);
                    direction.store(state.direction, Ordering::Release);
                    Self::send_state(&state, &state_sender);
                    let timer = Instant::now();

                    while Instant::now().duration_since(timer)
                        < Duration::from_millis(timeout_ms.load(Ordering::Acquire))
                    {
                        step = StepperMotor::run_motor(
                            step,
                            motor_1_handle,
                            motor_3_handle,
                            state.direction,
                        )
                        .await;
                        tokio::select! {
                            _ = shutdown_rx.recv() => break 'run,
                            _ = tokio::time::sleep(Duration::from_micros(dt)) => {}
                        }
                    }
                    StepperMotor::pause_motor(motor_1_handle, motor_3_handle);
                    tracing::debug!("stepper motor stopped!");

                    let mut switches = false;
                    while !switches {
                        tokio::select! {
                            _ = switch_14.next() => {}
                            _ = switch_15.next() => {}
                            _ = tokio::time::sleep(Duration::from_micros(dt)) => {switches=true}
                        }
                    }
                    tracing::debug!("emptied motor switch buffers.");

                    state.running = false;
                    running.store(state.running, Ordering::Release);
                    direction.store(state.direction, Ordering::Release);
                    Self::send_state(&state, &state_sender);
                } else {
                    tokio::time::sleep(Duration::from_micros(dt)).await;
                }
            }
            // `stop` turns the coils off and publishes the end of a run as it drops.
            tracing::debug!("stepper motor task stopped");
        });
        self.shutdown = Some((motor_handle, shutdown_tx));
        tracing::info!("stepper motor initiated.");
    }

    fn change_state(&mut self, state: Self::State) -> decide_protocol::Result<()> {
        let Some(notify) = self.req_sender.clone() else {
            return Err(DecideError::Component {
                source: StepperMotorError::SendError.into(),
            });
        };
        // The motor task has failed (#75): say so, rather than report a run that
        // won't happen.
        if notify.is_closed() {
            tracing::error!("stepper motor task has stopped; ignoring the state change");
            return Err(DecideError::Component {
                source: StepperMotorError::SendError.into(),
            });
        }
        self.direction.store(state.direction, Ordering::Release);
        self.running.store(state.running, Ordering::Release);

        if state.running {
            tokio::spawn(async move {
                if notify.send([state.running, state.direction]).await.is_err() {
                    tracing::error!("stepper motor task has stopped; the run was not started");
                }
            });
        }
        Ok(())
    }

    fn set_parameters(&mut self, params: Self::Params) -> decide_protocol::Result<()> {
        self.timeout_ms.store(params.timeout_ms, Ordering::Release);
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        Self::State {
            running: self.running.load(Ordering::Acquire),
            direction: self.direction.load(Ordering::Acquire),
        }
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {
            timeout_ms: self.timeout_ms.load(Ordering::Acquire),
        }
    }

    async fn shutdown(&mut self) {
        if let Some((mut motor_handle, sd_tx)) = self.shutdown.take() {
            // The motor task sees the closed channel, turns the coils off and exits.
            drop(sd_tx);
            match tokio::time::timeout(Self::SHUTDOWN_TIMEOUT, &mut motor_handle).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!("stepper motor task failed: {e}"),
                Err(_) => {
                    tracing::error!(
                        "stepper motor task did not stop; coils may still be energized"
                    );
                    motor_handle.abort();
                }
            }
        }
        self.disable_pwm();
    }
}

struct LinesVal([u8; 2]);

/// The motor's coils, as the guard below needs them.
trait Coils: Send {
    /// Turns every coil off.
    fn off(&self) -> Result<(), gpio_cdev::Error>;
}

/// The two coils' GPIO lines.
struct MotorLines {
    motor1: MultiLineHandle,
    motor3: MultiLineHandle,
}

impl Coils for MotorLines {
    fn off(&self) -> Result<(), gpio_cdev::Error> {
        self.motor1.set_values(&StepperMotor::ALL_OFF.0)?;
        self.motor3.set_values(&StepperMotor::ALL_OFF.0)
    }
}

/// Leaves the motor stopped however the motor task ends: normally at shutdown, by a
/// panic (a failed GPIO write mid-run, #75), or by `abort()` if it doesn't stop in
/// time. It turns the coils off, then clears `running` and publishes the end of a
/// run, so `get_state` doesn't keep reporting one.
struct StopOnExit<C: Coils> {
    coils: C,
    running: Arc<AtomicBool>,
    direction: Arc<AtomicBool>,
    sender: StateSender,
}

impl<C: Coils> Drop for StopOnExit<C> {
    fn drop(&mut self) {
        if let Err(e) = self.coils.off() {
            tracing::error!("stepper motor could not turn its coils off: {e}");
        }
        if self.running.swap(false, Ordering::AcqRel) {
            let state = proto::SmState {
                running: false,
                direction: self.direction.load(Ordering::Acquire),
            };
            StepperMotor::send_state(&state, &self.sender);
        }
    }
}

impl StepperMotor {
    const PWM_CHANNELS: [&'static str; 2] = ["0", "1"];
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
    /// How long to wait for a newly exported PWM channel to become writable.
    const EXPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
    const NUM_HALF_STEPS: usize = 8;
    const ALL_OFF: LinesVal = LinesVal([0, 0]);
    const HALF_STEPS: [(LinesVal, LinesVal); 8] = [
        (LinesVal([0, 1]), LinesVal([1, 0])),
        (LinesVal([0, 1]), LinesVal([0, 0])),
        (LinesVal([0, 1]), LinesVal([0, 1])),
        (LinesVal([0, 0]), LinesVal([0, 1])),
        (LinesVal([1, 0]), LinesVal([0, 1])),
        (LinesVal([1, 0]), LinesVal([0, 0])),
        (LinesVal([1, 0]), LinesVal([1, 0])),
        (LinesVal([0, 0]), LinesVal([1, 0])),
    ];

    fn disable_pwm(&self) {
        for pwm_address in Self::PWM_CHANNELS {
            let path = format!("/sys/class/pwm/{}/pwm{}/enable", self.pwm_chip, pwm_address);
            if let Err(e) = std::fs::write(&path, "0") {
                tracing::warn!("could not disable stepper motor PWM at {path}: {e}");
            }
        }
    }

    fn request_lines(chip: &mut Chip, lines: &[u32]) -> MultiLineHandle {
        chip.get_lines(lines)
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioLineReqError {
                    line: Vec::from(lines),
                }
                .into(),
            })
            .unwrap()
            .request(LineRequestFlags::OUTPUT, &[0, 0], "decide-rs")
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioFlagReqError {
                    line: Vec::from(lines),
                    flag: "OUTPUT".to_string(),
                }
                .into(),
            })
            .unwrap()
    }

    fn request_asynclines(chip: &mut Chip, lines: u32) -> AsyncLineEventHandle {
        let line = chip
            .get_line(lines)
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioLineReqError { line: vec![lines] }.into(),
            })
            .unwrap();
        AsyncLineEventHandle::new(
            line.events(
                LineRequestFlags::INPUT,
                EventRequestFlags::BOTH_EDGES,
                "decide-rs",
            )
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioFlagReqError {
                    line: vec![lines],
                    flag: "INPUT".to_string(),
                }
                .into(),
            })
            .unwrap(),
        )
        .map_err(|_e| DecideError::Component {
            source: StepperMotorError::GpioAsyncLineError {
                line: vec![lines as u8],
            }
            .into(),
        })
        .unwrap()
    }

    async fn poll_change(
        sw14: &mut AsyncLineEventHandle,
        sw15: &mut AsyncLineEventHandle,
        state_rx: &mut mpsc::Receiver<[bool; 2]>,
    ) -> proto::SmState {
        let mut state = proto::SmState {
            running: false,
            direction: false,
        };
        tokio::select! {

            Some(event) = sw14.next() => {
                let evt_type = event.map_err(|_e| DecideError::Component { source:
                    StepperMotorError::GpioAsyncEventError.into() }).unwrap().event_type();
                if (evt_type==EventType::RisingEdge)|(evt_type==EventType::FallingEdge) {
                    tracing::info!("stepper motor switch 14 pressed");
                    state.direction = false;
                    state.running = true;
                }
            }
            Some(event) = sw15.next() => {
                let evt_type = event.map_err(|_e| DecideError::Component { source:
                    StepperMotorError::GpioAsyncEventError.into() }).unwrap().event_type();
                if (evt_type==EventType::RisingEdge)|(evt_type==EventType::FallingEdge) {
                    tracing::info!("stepper motor switch 15 pressed");
                    state.direction = true;
                    state.running = true;
                }
            }
            Some(event) = state_rx.recv() => {
                if event.len() != 2 {
                    tracing::error!("stepper motor event poll received incorrect message");
                } else {
                    state.running = event[0];
                    state.direction = event[1];
                }
            }
        }
        state
    }

    /// The half step after `step` in the given direction (true is forward). Going
    /// back from 0 wraps to the last half step without underflowing (#41).
    fn next_step(step: usize, direction: bool) -> usize {
        if direction {
            (step + 1) % Self::NUM_HALF_STEPS
        } else {
            (step + Self::NUM_HALF_STEPS - 1) % Self::NUM_HALF_STEPS
        }
    }

    async fn run_motor(
        mut step: usize,
        handle1: &MultiLineHandle,
        handle3: &MultiLineHandle,
        direction: bool,
    ) -> usize {
        if direction {
            step = Self::next_step(step, direction);
            let step_1_values = &Self::HALF_STEPS[step].0;
            let step_3_values = &Self::HALF_STEPS[step].1;
            handle1
                .set_values(&step_1_values.0)
                .map_err(|_e| DecideError::Component {
                    source: StepperMotorError::GpioLineSetError {
                        value: Vec::from(step_1_values.0),
                    }
                    .into(),
                })
                .unwrap();
            handle3
                .set_values(&step_3_values.0)
                .map_err(|_e| DecideError::Component {
                    source: StepperMotorError::GpioLineSetError {
                        value: Vec::from(step_3_values.0),
                    }
                    .into(),
                })
                .unwrap();
        } else {
            step = Self::next_step(step, direction);
            let step_1_values = &Self::HALF_STEPS[step].0;
            let step_3_values = &Self::HALF_STEPS[step].1;
            handle1
                .set_values(&step_1_values.0)
                .map_err(|_e| DecideError::Component {
                    source: StepperMotorError::GpioLineSetError {
                        value: Vec::from(step_1_values.0),
                    }
                    .into(),
                })
                .unwrap();
            handle3
                .set_values(&step_3_values.0)
                .map_err(|_e| DecideError::Component {
                    source: StepperMotorError::GpioLineSetError {
                        value: Vec::from(step_3_values.0),
                    }
                    .into(),
                })
                .unwrap();
        }
        step
    }

    fn pause_motor(handle1: &MultiLineHandle, handle3: &MultiLineHandle) {
        let step_1_values = &Self::ALL_OFF;
        let step_3_values = &Self::ALL_OFF;
        handle1
            .set_values(&step_1_values.0)
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioLineSetError {
                    value: Vec::from(step_1_values.0),
                }
                .into(),
            })
            .unwrap();
        handle3
            .set_values(&step_3_values.0)
            .map_err(|_e| DecideError::Component {
                source: StepperMotorError::GpioLineSetError {
                    value: Vec::from(step_3_values.0),
                }
                .into(),
            })
            .unwrap();
    }
}

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

/// Configuration for the feeder's stepper motor (`StepperMotor`): two coils, each
/// on a PWM channel with two GPIO direction lines, and two switches that run the
/// motor by hand.
#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "StepperMotorConfig")]
pub struct Config {
    /// The GPIO chip of the first coil's lines and the switches, e.g. /dev/gpiochip1.
    chip1: String,
    /// The GPIO chip of the second coil's lines, e.g. /dev/gpiochip3.
    chip3: String,
    /// The offsets of the two switches' lines on `chip1`, e.g. [14, 15].
    switch_offsets: [u32; 2],
    /// The offsets of the first coil's lines on `chip1`, e.g. [13, 12].
    motor1_offsets: [u32; 2],
    /// The offsets of the second coil's lines on `chip3`, e.g. [19, 21].
    motor3_offsets: [u32; 2],
    /// The time between half steps in µs, e.g. 2000.
    dt: u64,
}

#[derive(Error, Debug)]
pub enum StepperMotorError {
    #[error("could not write value {value:?} to file {path:?}: {source}")]
    WriteError {
        path: String,
        value: String,
        source: std::io::Error,
    },
    #[error("could not initialize gpio device {dev:?}")]
    GpioChipError { dev: String },
    #[error("could not request lines {line:?} from gpio device")]
    GpioLineReqError { line: Vec<u32> },
    #[error("could not set gpio lines {line:?} to mode {flag:?}")]
    GpioFlagReqError { line: Vec<u32>, flag: String },
    #[error("could not set gpio line to values {value:?}")]
    GpioLineSetError { value: Vec<u8> },
    #[error("could not get async handle for gpio line {line:?}")]
    GpioAsyncLineError { line: Vec<u8> },
    #[error("could not get async event")]
    GpioAsyncEventError,
    #[error("could not send state update")]
    SendError,
}

/// Waits until `path` can be opened for writing. A PWM channel that was just
/// exported belongs to root until udev gives the gpio group access, a few
/// milliseconds later, so writing at once fails unless the controller runs as root
/// (#43). Returns the last error if it still can't be opened after `timeout`.
fn wait_until_writable(path: &str, timeout: std::time::Duration) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(_) => return Ok(()),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Coils that only count how often they were turned off.
    struct FakeCoils(Arc<std::sync::atomic::AtomicUsize>);

    impl Coils for FakeCoils {
        fn off(&self) -> Result<(), gpio_cdev::Error> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn guard(
        running: bool,
    ) -> (
        StopOnExit<FakeCoils>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<AtomicBool>,
        tokio::sync::mpsc::UnboundedReceiver<decide_protocol::StateUpdate>,
    ) {
        let offs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let running = Arc::new(AtomicBool::new(running));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = StopOnExit {
            coils: FakeCoils(offs.clone()),
            running: running.clone(),
            direction: Arc::new(AtomicBool::new(true)),
            sender: StateSender::new("stepper-motor".into(), tx),
        };
        (stop, offs, running, rx)
    }

    // The case in #75: a GPIO write fails mid-run and the task panics.
    #[tokio::test]
    async fn a_task_that_panics_mid_run_leaves_the_motor_stopped() {
        let (stop, offs, running, mut rx) = guard(true);
        let task = tokio::spawn(async move {
            let _stop = stop;
            tokio::task::yield_now().await;
            panic!("could not set the coil lines");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert_eq!(offs.load(Ordering::Acquire), 1);
        assert!(!running.load(Ordering::Acquire));
        let update = rx.try_recv().expect("the end of the run is published");
        let state = <proto::SmState as prost::Message>::decode(&update.state.value[..]).unwrap();
        assert!(!state.running && state.direction);
    }

    // Shutdown's abort, if the task doesn't stop in time, also turns the coils off.
    #[tokio::test]
    async fn an_aborted_task_leaves_the_motor_stopped() {
        let (stop, offs, _running, _rx) = guard(true);
        let task = tokio::spawn(async move {
            let _stop = stop;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(offs.load(Ordering::Acquire), 1);
    }

    // A task that ends between runs turns the coils off but publishes nothing.
    #[test]
    fn stopping_between_runs_publishes_nothing() {
        let (stop, offs, _running, mut rx) = guard(false);
        drop(stop);
        assert_eq!(offs.load(Ordering::Acquire), 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn steps_wrap_both_ways() {
        let last = StepperMotor::NUM_HALF_STEPS - 1;
        assert_eq!(StepperMotor::next_step(0, false), last);
        assert_eq!(StepperMotor::next_step(last, true), 0);
        assert_eq!(StepperMotor::next_step(3, true), 4);
        assert_eq!(StepperMotor::next_step(3, false), 2);
    }

    #[test]
    fn waits_for_a_writable_file() {
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir().join(format!("stepper-test-{}", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let path = path.to_str().unwrap().to_string();
        assert!(wait_until_writable(&path, Duration::ZERO).is_ok());
        std::fs::remove_file(&path).unwrap();

        // A file that never appears fails once the timeout has passed.
        let start = Instant::now();
        let result = wait_until_writable(&path, Duration::from_millis(50));
        assert!(result.is_err());
        assert!(start.elapsed() >= Duration::from_millis(50));
    }
}
