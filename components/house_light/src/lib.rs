use async_trait::async_trait;
use chrono::prelude::*;
use decide_protocol::{
    error::{ClientError, DecideError},
    Component, StateSender,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::{
    self,
    time::{sleep, Duration},
};
use tokio::{sync::Notify, task::JoinHandle};

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

pub struct HouseLight {
    manual: Arc<AtomicBool>, // true if manual input of brightness
    dyson: Arc<AtomicBool>,  // true if lights governed by sun position at lat/lon
    brightness: Arc<AtomicU8>,
    daytime: Arc<AtomicBool>,
    /// Seconds between updates, shared with the update task (#39).
    interval_sec: Arc<AtomicU64>,
    /// Wakes the update task when the interval changes.
    interval_changed: Arc<Notify>,
    config: Config,
    state_sender: StateSender,
    task_handle: Option<JoinHandle<()>>,
}

#[async_trait]
impl Component for HouseLight {
    type State = proto::HlState;
    type Params = proto::HlParams;
    type Config = Config;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/HlState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/HlParams";

    fn new(config: Self::Config, state_sender: StateSender) -> Self {
        HouseLight {
            manual: Arc::new(AtomicBool::new(false)),
            dyson: Arc::new(AtomicBool::new(true)),
            brightness: Arc::new(AtomicU8::new(0)),
            daytime: Arc::new(AtomicBool::new(false)),
            interval_sec: Arc::new(AtomicU64::new(300)),
            interval_changed: Arc::new(Notify::new()),
            config,
            state_sender,
            task_handle: None,
        }
    }

    async fn init(&mut self, config: Self::Config) {
        // Export and enable the PWM channel here rather than in new(), so a failure
        // stops startup cleanly (#68).
        let pwm_address: String = String::from("/sys/class/pwm/pwmchip2/pwm1/");
        if !std::path::Path::new(&pwm_address).exists() {
            let export_loc = String::from("/sys/class/pwm/pwmchip2/export");
            fs::write(export_loc.clone(), "1")
                .map_err(|e| DecideError::Component {
                    source: HouseLightError::WriteError {
                        path: export_loc.clone(),
                        value: "1".to_string(),
                        source: e,
                    }
                    .into(),
                })
                .unwrap()
        }
        let period = config.period.to_string();
        let configs: Vec<&str> = vec!["period", &period, "polarity", "inversed", "enable", "1"];
        for pair in configs.chunks(2) {
            let write_loc = format!("{}{}", pwm_address, pair[0]);
            wait_until_writable(&write_loc, EXPORT_TIMEOUT)
                .and_then(|()| fs::write(&write_loc, pair[1]))
                .map_err(|e| DecideError::Component {
                    source: HouseLightError::WriteError {
                        path: write_loc,
                        value: pair[1].to_string(),
                        source: e,
                    }
                    .into(),
                })
                .unwrap()
        }
        let manual = self.manual.clone();
        let fake_sun = self.dyson.clone();
        let brightness = self.brightness.clone();
        let daytime = self.daytime.clone();
        let interval_sec = self.interval_sec.clone();
        let interval_changed = self.interval_changed.clone();
        let sender = self.state_sender.clone();
        //let period = config.period;

        self.task_handle = Some(tokio::spawn(async move {
            loop {
                if manual.load(Ordering::Acquire) {
                    // manual brightness setting
                    let bt = brightness.load(Ordering::Acquire);
                    let dt = bt > 0;
                    Self::send_state(
                        &Self::State {
                            manual: true,
                            dyson: false,
                            brightness: bt as i32,
                            daytime: dt,
                        },
                        &sender,
                    );
                } else {
                    // normal daylight setting

                    let dyson = fake_sun.load(Ordering::Relaxed);
                    let altitude = HouseLight::calc_altitude(
                        dyson,
                        config.fake_dawn,
                        config.fake_dusk,
                        config.lat,
                        config.lon,
                    );
                    let new_brightness =
                        HouseLight::calc_brightness(altitude, config.max_brightness);
                    let dt = new_brightness > 0;
                    daytime.store(dt, Ordering::Release);
                    Self::write_brightness(
                        new_brightness,
                        config.device_path.clone(),
                        config.period,
                    );
                    brightness.store(new_brightness, Ordering::Relaxed);
                    Self::send_state(
                        &Self::State {
                            manual: false,
                            dyson,
                            brightness: new_brightness as i32,
                            daytime: dt,
                        },
                        &sender,
                    );
                }
                // A new interval takes effect at once, with an update now.
                tokio::select! {
                    _ = sleep(Duration::from_secs(interval_sec.load(Ordering::Relaxed))) => {}
                    _ = interval_changed.notified() => {}
                }
            }
        }));
        tracing::info!("house light initiated");
    }

    fn change_state(&mut self, state: Self::State) -> decide_protocol::Result<()> {
        self.manual.store(state.manual, Ordering::Relaxed);
        self.dyson.store(state.dyson, Ordering::Relaxed);

        // Change brightness immediately
        let new_brightness = if state.manual {
            let new_brightness = state.brightness as u8;
            Self::write_brightness(
                new_brightness,
                self.config.device_path.clone(),
                self.config.period.clone(),
            );
            self.brightness.store(new_brightness, Ordering::Relaxed);
            new_brightness
        } else {
            let d = self.dyson.load(Ordering::Relaxed);
            let altitude = HouseLight::calc_altitude(
                d,
                self.config.fake_dawn,
                self.config.fake_dusk,
                self.config.lat,
                self.config.lon,
            );
            let new_brightness = HouseLight::calc_brightness(altitude, self.config.max_brightness);
            let dt = new_brightness > 0;
            self.daytime.store(dt, Ordering::Release);
            Self::write_brightness(
                new_brightness,
                self.config.device_path.clone(),
                self.config.period.clone(),
            );
            self.brightness.store(new_brightness, Ordering::Relaxed);
            new_brightness
        };

        let new_state = Self::State {
            manual: state.manual,
            dyson: state.dyson,
            brightness: new_brightness as i32,
            daytime: self.daytime.load(Ordering::Relaxed),
        };
        Self::send_state(&new_state, &self.state_sender);

        Ok(())
    }

    fn set_parameters(&mut self, params: Self::Params) -> decide_protocol::Result<()> {
        // 0 would publish in a tight loop.
        if params.clock_interval_sec < 1 {
            return Err(ClientError::InvalidParams.into());
        }
        self.interval_sec
            .store(params.clock_interval_sec as u64, Ordering::Relaxed);
        self.interval_changed.notify_one();
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        Self::State {
            manual: self.manual.load(Ordering::Relaxed),
            dyson: self.dyson.load(Ordering::Relaxed),
            brightness: self.brightness.load(Ordering::Relaxed) as i32,
            daytime: self.daytime.load(Ordering::Relaxed),
        }
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {
            clock_interval_sec: self.interval_sec.load(Ordering::Relaxed) as i64,
        }
    }

    async fn shutdown(&mut self) {
        if let Some(task_handle) = self.task_handle.take() {
            task_handle.abort();
            match task_handle.await {
                Err(e) if e.is_cancelled() => {}
                // A panic, such as failing to open the hardware at startup (#37).
                Err(e) => tracing::error!("house light task failed: {e}"),
                Ok(()) => tracing::warn!("house light task had already stopped"),
            }
        }
    }
}

impl HouseLight {
    fn calc_brightness(altitude: f64, max_brightness: u8) -> u8 {
        let x = (altitude.sin() * (max_brightness as f64)).round() as u8;
        //let brightness = max(0.0, x); //trait 'Ord' is not implemented for '{float}'
        if x > 0 {
            x
        } else {
            0
        }
    }
    /// The time of day in hours, with the minutes and seconds as a fraction (#40).
    fn hour_of_day(time: &impl Timelike) -> f64 {
        time.hour() as f64 + time.minute() as f64 / 60.0 + time.second() as f64 / 3600.0
    }

    /// The fake sun's altitude in radians at `hour`: it rises at `dawn`, peaks
    /// halfway to `dusk` and sets at `dusk`, all in hours of the day. Outside that
    /// span the altitude is past pi, so its sine, and the brightness, is negative.
    fn fake_altitude(hour: f64, dawn: f64, dusk: f64) -> f64 {
        let x: f64 = (hour + 24.0 - dawn) % 24.0;
        let y: f64 = (dusk + 24.0 - dawn) % 24.0;
        (x / y) * std::f64::consts::PI
    }

    fn calc_altitude(dyson: bool, dawn: f64, dusk: f64, lat: f64, lon: f64) -> f64 {
        if dyson {
            let now = Local::now();
            tracing::debug!("fake clock specified, time is {:?}", now);
            Self::fake_altitude(Self::hour_of_day(&now), dawn, dusk)
        } else {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_e| DecideError::Component {
                    source: HouseLightError::SysTimeError.into(),
                })
                .unwrap();
            tracing::debug!("fake clock not specified, time is {:?}", now);
            sun::pos(now.as_millis() as i64, lat, lon).altitude
        }
    }
    fn write_brightness(new_brightness: u8, pwm_path: String, period: f64) {
        let duty_cycle: u32 = (period * (1.0 - (new_brightness as f64 / 255.0))) as u32;
        let path = fs::canonicalize(PathBuf::from(pwm_path.clone()))
            .map_err(|_e| DecideError::Component {
                source: HouseLightError::InvalidFs {
                    requested: pwm_path.clone(),
                }
                .into(),
            })
            .unwrap();
        fs::write(path.clone(), duty_cycle.to_string())
            .map_err(|e| DecideError::Component {
                source: HouseLightError::WriteError {
                    path: pwm_path.clone(),
                    value: duty_cycle.to_string(),
                    source: e,
                }
                .into(),
            })
            .unwrap();
        tracing::info!("house light brightness set to {:?} ", new_brightness);
    }
}

/// How long to wait for a newly exported PWM channel to become writable.
const EXPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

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

/// Configuration for the house light (`HouseLight`), a PWM channel whose brightness
/// follows the altitude of the sun, either the real sun at `lat` and `lon` or a fake
/// sun that rises at `fake_dawn` and sets at `fake_dusk`.
#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "HouseLightConfig")]
pub struct Config {
    /// The PWM channel's duty-cycle file. The house light always sets up pwmchip2's
    /// channel 1, so this is /sys/class/pwm/pwmchip2/pwm1/duty_cycle.
    device_path: String,
    /// The PWM period in ns, e.g. 1000000; the brightness sets the duty cycle as a
    /// fraction of it.
    period: f64,
    /// When the fake sun rises, in hours of the day, e.g. 7 or 7.5 for 07:30.
    fake_dawn: f64,
    /// When the fake sun sets, in hours of the day, e.g. 19.
    fake_dusk: f64,
    /// The latitude for the real sun, in degrees.
    lat: f64,
    /// The longitude for the real sun, in degrees.
    lon: f64,
    /// The brightness when the sun is overhead, 0-255.
    max_brightness: u8,
}

#[derive(Error, Debug)]
pub enum HouseLightError {
    #[error("could not find file for writing brightness value: {requested:?}")]
    InvalidFs { requested: String },
    #[error("could not write value {value:?} to file {path:?}: {source}")]
    WriteError {
        path: String,
        value: String,
        source: std::io::Error,
    },
    #[error("could not acquire Unix-Epoch time from system")]
    SysTimeError,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn hour_of_day_counts_minutes_and_seconds() {
        let time = NaiveTime::from_hms_opt(7, 30, 36).unwrap();
        assert!((HouseLight::hour_of_day(&time) - 7.51).abs() < 1e-9);
    }

    #[test]
    fn fake_sun_rises_at_dawn() {
        let altitude = |h| HouseLight::fake_altitude(h, 7.0, 19.0);
        assert_eq!(altitude(7.0), 0.0);
        assert!((altitude(13.0) - PI / 2.0).abs() < 1e-9);
        assert!((altitude(19.0) - PI).abs() < 1e-9);
        // half an hour after dawn the light is already on
        assert!(HouseLight::calc_brightness(altitude(7.5), 255) > 0);
        // and before dawn it is off
        assert_eq!(HouseLight::calc_brightness(altitude(6.5), 255), 0);
    }
}
