//! Basic audio for overlays without GStreamer.
//!
//! `audio_shim.js` (a user script) forwards `<audio>` playback requests from the page as
//! console messages starting with [`MARKER`]; this module decodes them with rodio
//! (WAV/MP3/Ogg Vorbis/FLAC) and plays them on the default output device (WASAPI on
//! Windows). The output device is opened lazily
//! on the first sound, so silent overlays never touch the audio stack.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use base64::Engine;
use rodio::source::EmptyCallback;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player};
use serde::Deserialize;

use crate::app::Event;

pub const SHIM: &str = include_str!("audio_shim.js");
pub const MARKER: &str = "\u{1}browsingway-audio:";
const MAX_SOUND_BYTES: usize = 32 * 1024 * 1024;

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Command {
    Load { src: String, data: String },
    Play { id: u32, src: String, volume: f32, #[serde(rename = "loop")] looping: bool },
    Pause { id: u32 },
    Volume { id: u32, volume: f32 },
}

/// Parses a console message; `None` if it is not an audio bridge message.
pub fn parse(message: &str) -> Option<Result<Command, String>> {
    let payload = &message[message.find(MARKER)? + MARKER.len()..];
    Some(serde_json::from_str(payload).map_err(|e| e.to_string()))
}

struct Sound {
    player: Player,
    volume: f32,
}

pub struct Audio {
    output: Option<MixerDeviceSink>,
    output_failed: bool,
    clips: HashMap<String, Arc<[u8]>>,
    sounds: HashMap<u32, Sound>,
    muted: bool,
    /// Receives an [`Event::AudioEnded`] for every sound that finished playing.
    ended: Sender<Event>,
}

impl Audio {
    pub fn new(muted: bool, ended: Sender<Event>) -> Self {
        Self { output: None, output_failed: false, clips: HashMap::new(), sounds: HashMap::new(), muted, ended }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        for sound in self.sounds.values() {
            sound.player.set_volume(self.gain(sound.volume));
        }
    }

    pub fn handle(&mut self, command: Command) {
        match command {
            Command::Load { src, data } => match base64::engine::general_purpose::STANDARD.decode(data) {
                Ok(bytes) if bytes.len() <= MAX_SOUND_BYTES => {
                    self.clips.insert(src, bytes.into());
                }
                Ok(_) => log::warn!("sound {src} is too large"),
                Err(error) => log::warn!("sound {src}: {error}"),
            },
            Command::Play { id, src, volume, looping } => self.play(id, &src, volume, looping),
            Command::Pause { id } => {
                if let Some(sound) = self.sounds.get(&id) {
                    sound.player.pause();
                }
            }
            Command::Volume { id, volume } => {
                let gain = self.gain(volume);
                if let Some(sound) = self.sounds.get_mut(&id) {
                    sound.volume = volume;
                    sound.player.set_volume(gain);
                }
            }
        }
    }

    fn play(&mut self, id: u32, src: &str, volume: f32, looping: bool) {
        let gain = self.gain(volume);
        // Resume a paused sound instead of restarting it.
        if let Some(sound) = self.sounds.get_mut(&id)
            && sound.player.is_paused()
            && !sound.player.empty()
        {
            sound.volume = volume;
            sound.player.set_volume(gain);
            sound.player.play();
            return;
        }
        let Some(clip) = self.clips.get(src).cloned() else {
            log::warn!("play of unknown sound {src}");
            return self.finished(id);
        };
        let source = match Decoder::new(Cursor::new(clip)) {
            Ok(source) => source,
            Err(error) => {
                log::warn!("cannot decode {src}: {error}");
                return self.finished(id);
            }
        };
        let Some(output) = self.output() else {
            // No audio device: let the page's "ended" handlers run anyway.
            return self.finished(id);
        };
        let player = Player::connect_new(output.mixer());
        player.set_volume(gain);
        if looping {
            use rodio::Source;
            player.append(source.repeat_infinite());
        } else {
            player.append(source);
            let ended = self.ended.clone();
            player.append(EmptyCallback::new(Box::new(move || {
                let _ = ended.send(Event::AudioEnded(id));
            })));
        }
        // Replacing an older sound with the same id drops (stops) it.
        self.sounds.insert(id, Sound { player, volume });
    }

    fn finished(&self, id: u32) {
        let _ = self.ended.send(Event::AudioEnded(id));
    }

    pub fn forget(&mut self, id: u32) {
        self.sounds.remove(&id);
    }

    fn gain(&self, volume: f32) -> f32 {
        if self.muted { 0.0 } else { volume.clamp(0.0, 1.0) }
    }

    fn output(&mut self) -> Option<&MixerDeviceSink> {
        if self.output.is_none() && !self.output_failed {
            match DeviceSinkBuilder::open_default_sink() {
                Ok(mut sink) => {
                    sink.log_on_drop(false);
                    self.output = Some(sink);
                }
                Err(error) => {
                    log::warn!("no audio output: {error}");
                    self.output_failed = true;
                }
            }
        }
        self.output.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bridge_messages() {
        let message = format!("{MARKER}{{\"op\":\"play\",\"id\":3,\"src\":\"https://x/a.mp3\",\"volume\":0.5,\"loop\":true}}");
        assert_eq!(
            parse(&message),
            Some(Ok(Command::Play { id: 3, src: "https://x/a.mp3".into(), volume: 0.5, looping: true }))
        );
        assert_eq!(parse("hello"), None);
        assert!(matches!(parse(&format!("{MARKER}{{bad")), Some(Err(_))));
    }

    #[test]
    fn muting_and_unknown_sounds_are_harmless() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut audio = Audio::new(true, tx);
        assert_eq!(audio.gain(0.7), 0.0);
        audio.handle(Command::Play { id: 1, src: "missing".into(), volume: 1.0, looping: false });
        audio.handle(Command::Pause { id: 1 });
        audio.set_muted(false);
        assert_eq!(audio.gain(1.5), 1.0);
    }
}
