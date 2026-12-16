use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::tasklets::PlaybackError;
use alsa::{pcm::PCM, Direction};
use async_trait::async_trait;
use atomic_wait::{wait, wake_all};
use decide_protocol::{error::DecideError, Component, StateSender};

mod tasklets;

pub struct AlsaPlayback {
    conf_path: Arc<Mutex<String>>,
    audio_id: Arc<Mutex<String>>,
    audio_count: Arc<AtomicU32>,
    channels: bool,
    sample_rate: Arc<AtomicU32>,
    playback: Arc<AtomicU32>, //pause or resume
    frames: Arc<AtomicU32>,
    playback_queue: Arc<Mutex<HashMap<OsString, (Vec<i16>, u32)>>>,
    state_sender: StateSender,
    import_switch: Arc<AtomicU32>,
    stopping: Arc<AtomicBool>,
    playback_thread: Option<thread::JoinHandle<()>>,
}

#[async_trait]
impl Component for AlsaPlayback {
    type State = proto::SaState;
    type Params = proto::SaParams;
    type Config = tasklets::Config;
    const STATE_TYPE_URL: &'static str = "type.googleapis.com/SaState";
    const PARAMS_TYPE_URL: &'static str = "type.googleapis.com/SaParams";

    fn new(_config: Self::Config, state_sender: StateSender) -> Self {
        AlsaPlayback {
            audio_id: Arc::new(Mutex::new(String::from("None"))),
            conf_path: Arc::new(Mutex::new(String::from("None"))),
            audio_count: Arc::new(AtomicU32::new(0)),
            channels: false, //mono
            sample_rate: Arc::new(AtomicU32::new(0)),
            playback: Arc::new(AtomicU32::new(0)), //0: Stopped, 1: Playing
            frames: Arc::new(AtomicU32::new(0)),
            playback_queue: Arc::new(Mutex::new(HashMap::new())),
            state_sender,
            import_switch: Arc::new(AtomicU32::new(1)),
            stopping: Arc::new(AtomicBool::new(false)),
            playback_thread: None,
        }
    }

    async fn init(&mut self, config: Self::Config) {
        // Playback state message
        let audio_id = self.audio_id.clone();
        let playback = self.playback.clone();
        let frames = self.frames.clone();
        // Playback thread communication
        let sender = self.state_sender.clone();
        let queue = self.playback_queue.clone();
        let import_switch2 = self.import_switch.clone();
        let stopping = self.stopping.clone();

        self.channels = match config.channels {
            1 => false,
            2 => true,
            _ => {
                tracing::error!(
                    "invalid number of audio channels specified in config {:?}",
                    config.channels
                );
                false
            }
        };
        self.sample_rate
            .store(config.sample_rate, Ordering::Release);
        //playback thread
        // Named so it can be told apart in logs, top -H and kernel oopses; an unnamed
        // thread would inherit the tokio worker's name.
        let builder = thread::Builder::new().name("sound-alsa".into());
        // The thread has to own the sound card, so it opens and sets it up itself and
        // reports back once it's ready; a failure there stops startup (#68).
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let device = config.audio_device.clone();
        let spawned = builder.spawn(move || {
            let audio_dev = PCM::new(&config.audio_device.clone(), Direction::Playback, false)
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::HardwareSetupError {
                        tag: "PCM initialization".to_string(),
                    }
                    .into(),
                })
                .unwrap();
            tracing::debug!(
                "sound-alsa - pcm device created on {:?}",
                config.audio_device.clone()
            );
            tasklets::get_hw_config(&audio_dev, &config).unwrap();

            let mixer = alsa::mixer::Mixer::new(&config.card.clone(), false)
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::SoftwareSetupError {
                        tag: "mixer initialization".to_string(),
                    }
                    .into(),
                })
                .unwrap();
            let selem_id = alsa::mixer::SelemId::new("PCM", 0);
            let selem = mixer
                .find_selem(&selem_id)
                .ok_or_else(|| {
                    format!(
                        "Couldn't find selem with name '{}'.",
                        selem_id.get_name().unwrap_or("unnamed")
                    )
                })
                .unwrap();
            selem
                .set_playback_volume_range(0, 100)
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::SoftwareSetupError {
                        tag: "volume range".to_string(),
                    }
                    .into(),
                })
                .unwrap();
            selem
                .set_playback_volume_all(config.volume as i64)
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::SoftwareSetupError {
                        tag: "volume".to_string(),
                    }
                    .into(),
                })
                .unwrap();
            drop(mixer);

            // let mut mmap = audio_dev.direct_mmap_playback::<i16>();
            let mut io = audio_dev
                .io_i16()
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::SoftwareSetupError {
                        tag: "IO: 16bit".to_string(),
                    }
                    .into(),
                })
                .unwrap();

            // hw_params leaves the stream prepared, with its USB endpoint running: about
            // 1000 interrupts a second on the boxes. Idle it until the first stimulus,
            // which prepares the stream again.
            tasklets::run_dry(&audio_dev, &mut io, config.channels);
            let _ = ready_tx.send(());

            // shutdown() sets `stopping` and wakes both waits. A wait can also return
            // spuriously, so each one rechecks its condition.
            'stim: loop {
                // block & await completion of import - change to 0
                while import_switch2.load(Ordering::Acquire) == 1
                    && !stopping.load(Ordering::Acquire)
                {
                    wait(&import_switch2, 1);
                }
                // playback loop
                // Block and await playback change to 1
                while playback.load(Ordering::Acquire) == 0 && !stopping.load(Ordering::Acquire) {
                    wait(&playback, 0);
                }
                if stopping.load(Ordering::Acquire) {
                    break 'stim;
                }
                tracing::info!("sound-alsa: starting playback!");
                let stim = audio_id
                    .lock()
                    .map_err(|_e| DecideError::Component {
                        source: PlaybackError::PlaybackMemoryError {
                            tag: "stimulus id lock".to_string(),
                        }
                        .into(),
                    })
                    .unwrap();
                let stim_name = OsString::from(stim.clone());
                let stim_queue = queue
                    .lock()
                    .map_err(|_e| DecideError::Component {
                        source: PlaybackError::PlaybackMemoryError {
                            tag: "playback queue lock".to_string(),
                        }
                        .into(),
                    })
                    .unwrap();
                // change_state checks the name, so this shouldn't happen; if it does,
                // skip the stimulus rather than stop the thread (#76).
                let Some(data) = stim_queue.get(&*stim_name) else {
                    tracing::error!("sound-alsa has no stimulus {:?}; not playing it", stim);
                    playback.store(0, Ordering::Release);
                    continue 'stim;
                };

                let frame_count = data.1.clone();
                frames.store(frame_count.clone(), Ordering::Release);

                Self::send_state(
                    &Self::State {
                        audio_id: stim_name.clone().into_string().unwrap(),
                        playback: true,
                        frame_count: frame_count.clone(),
                    },
                    &sender,
                );
                match audio_dev.prepare() {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!(
                            "sound-alsa failed to prepare for playback\
                                        , recovering from {:?}",
                            e
                        );
                        audio_dev
                            .recover(e.errno() as std::os::raw::c_int, true)
                            .map_err(|_e| DecideError::Component {
                                source: PlaybackError::PlaybackError {
                                    tag: "recover".to_string(),
                                }
                                .into(),
                            })
                            .unwrap();
                    }
                }
                if !tasklets::playback_io(&audio_dev, &mut io, &data.0, frame_count, &playback)
                    .unwrap()
                {
                    continue 'stim;
                }
                tracing::info!("sound-alsa: playback complete!");
                // playback finished without interruption. Send info about completed stim
                Self::send_state(
                    &Self::State {
                        audio_id: stim_name.clone().into_string().unwrap(),
                        playback: false,
                        frame_count: frame_count.clone(),
                    },
                    &sender,
                );
                playback.store(0, Ordering::Release);
                //audio_dev.drop().unwrap();
            }
            // Close the device here, while the controller is still running, rather than
            // leaving it to the kernel at process exit. Idle the stream first: closing
            // while its USB endpoint runs has oopsed the boxes' kernel (#36).
            tasklets::run_dry(&audio_dev, &mut io, config.channels);
            // The driver cancels the endpoint's transfers without waiting for them.
            thread::sleep(Self::CLOSE_DELAY);
            tracing::debug!("sound-alsa closing device in state {:?}", audio_dev.state());
            drop(io);
            drop(audio_dev);
            tracing::debug!("sound-alsa playback thread stopped, device closed");
        });
        match spawned {
            Ok(handle) => self.playback_thread = Some(handle),
            Err(e) => panic!("sound-alsa could not start its playback thread: {e}"),
        }
        // The sender is dropped without a send if the thread panics while setting up.
        if ready_rx.await.is_err() {
            panic!("sound-alsa could not set up {:?}", device);
        }
        tracing::info!("sound-alsa initiated.");
    }

    fn change_state(&mut self, state: Self::State) -> decide_protocol::Result<()> {
        let current_pb = self.playback.load(Ordering::Acquire);
        //compare sent playback control signal against current control
        match state.playback {
            true => {
                match current_pb {
                    1 => {
                        tracing::error!(
                            "Requested stim while already playing. Send next or stop first."
                        )
                    }
                    0 => {
                        // An unknown stimulus would stop the playback thread (#76).
                        if !self.has_stimulus(&state.audio_id)? {
                            tracing::error!(
                                "sound-alsa has no stimulus {:?}; check the stimulus list and directory",
                                state.audio_id
                            );
                            return Err(DecideError::Component {
                                source: PlaybackError::StimulusMissing {
                                    name: state.audio_id,
                                }
                                .into(),
                            });
                        }
                        let mut audio_id =
                            self.audio_id.lock().map_err(|_e| DecideError::Component {
                                source: PlaybackError::PlaybackMemoryError {
                                    tag: "stimulus id lock".to_string(),
                                }
                                .into(),
                            })?; // this will block if playback is underway
                        *audio_id = state.audio_id;
                        self.playback.store(1, Ordering::Release);
                        let pb = self.playback.as_ref();
                        wake_all(pb);
                    }
                    _ => {
                        tracing::error!("Invalid Playback value detected {:?}", current_pb)
                    }
                }
            }
            false => {
                match current_pb {
                    1 => {
                        // playback requested interruption
                        self.playback.store(0, Ordering::Release);
                        tracing::debug!("sound-alsa requested interrupt.");
                    }
                    0 => {
                        tracing::info!("sound-alsa requested to stop while already stopped.");
                        // Self::send_state(&Self::State {
                        //     audio_id: stim_name.clone().into_string().unwrap(),
                        //     playback: false,
                        //     frame_count: frame_count.clone()
                        // }, &sender);
                    }
                    _ => {
                        tracing::error!(
                            "sound-alsa invalid playback value detected {:?}",
                            current_pb
                        )
                    }
                }
            }
        };
        //we do not send actual state change PUB messages in change_state(), since it's more important
        //that PUB msgs come from the playback thread
        Ok(())
    }

    fn set_parameters(&mut self, params: Self::Params) -> decide_protocol::Result<()> {
        //stop playback & initiate import when params are changed:
        self.playback.store(0, Ordering::Release);

        // Import only when the file changes. The path is kept, not taken, so asking
        // for the same file again neither clears it nor reloads the stimuli.
        let mut current_conf = self.conf_path.lock().map_err(|_e| DecideError::Component {
            source: PlaybackError::PlaybackMemoryError {
                tag: "config path lock".to_string(),
            }
            .into(),
        })?;
        tracing::info!(
            "sound-alsa current config file :{:?}, provided config file {:?}",
            *current_conf,
            params.conf_path
        );
        if params.conf_path == *current_conf {
            return Ok(());
        }
        // this will block if playback is underway
        self.playback_queue
            .lock()
            .map_err(|_e| DecideError::Component {
                source: PlaybackError::PlaybackMemoryError {
                    tag: "stimulus queue lock".to_string(),
                }
                .into(),
            })?
            .clear();
        self.audio_count.store(0, Ordering::Relaxed);
        self.import_switch.store(1, Ordering::Release);
        let imported =
            tasklets::import_audio(&self.playback_queue, self.channels, &params.conf_path);
        // The playback thread waits for the import to finish, whether or not it worked.
        self.import_switch.store(0, Ordering::Release);
        wake_all(self.import_switch.as_ref());
        match imported {
            Ok(count) => {
                self.audio_count.store(count, Ordering::Relaxed);
                *current_conf = params.conf_path;
                Ok(())
            }
            Err(e) => {
                // A failed file isn't kept, so asking for it again retries.
                tracing::error!("sound-alsa could not import stimuli: {e}");
                *current_conf = String::new();
                Err(DecideError::Component { source: e.into() })
            }
        }
    }

    fn get_state(&self) -> Self::State {
        Self::State {
            audio_id: self
                .audio_id
                .lock()
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::PlaybackMemoryError {
                        tag: "stimulus id lock".to_string(),
                    }
                    .into(),
                })
                .unwrap()
                .clone(),
            playback: if self.playback.load(Ordering::Acquire) == 1 {
                true
            } else {
                false
            },
            frame_count: self.frames.load(Ordering::Acquire),
        }
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {
            conf_path: self
                .conf_path
                .lock()
                .map_err(|_e| DecideError::Component {
                    source: PlaybackError::PlaybackMemoryError {
                        tag: "config path lock".to_string(),
                    }
                    .into(),
                })
                .unwrap()
                .clone(),
            audio_count: self.audio_count.load(Ordering::Relaxed),
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
        }
    }

    async fn shutdown(&mut self) {
        let Some(handle) = self.playback_thread.take() else {
            return;
        };
        self.stopping.store(true, Ordering::Release);
        // ends a playback in progress
        self.playback.store(0, Ordering::Release);
        let playback = self.playback.clone();
        let import_switch = self.import_switch.clone();
        let stopped = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Self::SHUTDOWN_TIMEOUT;
            // A wake can land just before the thread starts to wait, so keep waking it
            // until it exits.
            while !handle.is_finished() {
                if Instant::now() >= deadline {
                    return false;
                }
                wake_all(playback.as_ref());
                wake_all(import_switch.as_ref());
                thread::sleep(Duration::from_millis(10));
            }
            if handle.join().is_err() {
                tracing::error!("sound-alsa playback thread panicked");
            }
            true
        })
        .await;
        if !matches!(stopped, Ok(true)) {
            tracing::error!("sound-alsa playback thread did not stop; the device is still open");
        }
    }
}

impl AlsaPlayback {
    /// Whether `name` is one of the loaded stimuli.
    fn has_stimulus(&self, name: &str) -> decide_protocol::Result<bool> {
        let queue = self
            .playback_queue
            .lock()
            .map_err(|_e| DecideError::Component {
                source: PlaybackError::PlaybackMemoryError {
                    tag: "stimulus queue lock".to_string(),
                }
                .into(),
            })?;
        Ok(queue.contains_key(std::ffi::OsStr::new(name)))
    }

    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
    const CLOSE_DELAY: Duration = Duration::from_millis(20);
}

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playback() -> AlsaPlayback {
        let config = tasklets::Config {
            audio_device: "plughw:1".into(),
            card: "hw:1".into(),
            volume: 50,
            sample_rate: 44100,
            channels: 1,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let playback = AlsaPlayback::new(config, StateSender::new("sound".into(), tx));
        playback
            .playback_queue
            .lock()
            .unwrap()
            .insert(OsString::from("song_1"), (vec![0; 4], 4));
        playback
    }

    // A name that isn't loaded used to stop the playback thread for good (#76).
    #[test]
    fn an_unknown_stimulus_is_refused() {
        let mut playback = playback();
        let state = proto::SaState {
            audio_id: "song_2".into(),
            playback: true,
            frame_count: 0,
        };
        let error = playback.change_state(state).unwrap_err().to_string();
        assert!(error.contains("song_2"), "{error}");
        assert_eq!(playback.playback.load(Ordering::Acquire), 0);
        assert_eq!(*playback.audio_id.lock().unwrap(), "None");
    }

    /// A fresh directory with `song_1.wav` (four silent mono frames) and a
    /// stimulus file listing `names`.
    fn stimulus_dir(test: &str, names: &[&str]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sound-alsa-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let data = [0u8; 8];
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(1u16.to_le_bytes()); // mono
        wav.extend(44100u32.to_le_bytes());
        wav.extend((44100u32 * 2).to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(dir.join("song_1.wav"), wav).unwrap();
        let stimuli: Vec<String> = names
            .iter()
            .map(|n| format!("{{\"name\": \"{n}\"}}"))
            .collect();
        std::fs::write(
            dir.join("stimuli.json"),
            format!(
                "{{\"stimulus_root\": {:?}, \"stimuli\": [{}]}}",
                dir.display().to_string(),
                stimuli.join(", ")
            ),
        )
        .unwrap();
        dir
    }

    fn load(playback: &mut AlsaPlayback, path: &std::path::Path) -> decide_protocol::Result<()> {
        playback.set_parameters(proto::SaParams {
            conf_path: path.display().to_string(),
            audio_count: 0,
            sample_rate: 44100,
        })
    }

    // Listed stimuli with no file are skipped; asking for the same file again keeps
    // it and its stimuli, where it used to clear the path.
    #[test]
    fn stimuli_load_from_the_listed_files() {
        let dir = stimulus_dir("load", &["song_1", "song_2"]);
        let mut playback = playback();
        load(&mut playback, &dir.join("stimuli.json")).unwrap();
        assert!(playback.has_stimulus("song_1").unwrap());
        assert!(!playback.has_stimulus("song_2").unwrap());
        assert_eq!(playback.get_parameters().audio_count, 1);
        load(&mut playback, &dir.join("stimuli.json")).unwrap();
        let params = playback.get_parameters();
        assert_eq!(
            params.conf_path,
            dir.join("stimuli.json").display().to_string()
        );
        assert_eq!(params.audio_count, 1);
        assert_eq!(playback.import_switch.load(Ordering::Acquire), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // A file decide-core can't read, or can't parse, gets an error reply and leaves
    // the component working, where it used to stop it.
    #[test]
    fn a_bad_stimulus_file_is_an_error_reply() {
        let dir = stimulus_dir("bad", &["song_1"]);
        let mut playback = playback();
        let error = load(&mut playback, &dir.join("missing.json"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing.json"), "{error}");
        std::fs::write(dir.join("broken.json"), "{ not json").unwrap();
        let error = load(&mut playback, &dir.join("broken.json"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not parse"), "{error}");
        let params = playback.get_parameters();
        assert_eq!((params.conf_path.as_str(), params.audio_count), ("", 0));
        assert_eq!(playback.import_switch.load(Ordering::Acquire), 0);
        // and a good file still loads afterwards
        load(&mut playback, &dir.join("stimuli.json")).unwrap();
        assert!(playback.has_stimulus("song_1").unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_loaded_stimulus_starts_playback() {
        let mut playback = playback();
        let state = proto::SaState {
            audio_id: "song_1".into(),
            playback: true,
            frame_count: 0,
        };
        playback.change_state(state).unwrap();
        assert_eq!(playback.playback.load(Ordering::Acquire), 1);
        assert_eq!(*playback.audio_id.lock().unwrap(), "song_1");
    }
}
