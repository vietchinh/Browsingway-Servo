//! Basic audio for overlays without GStreamer.
//!
//! `audio_shim.js` (a user script) forwards `<audio>` playback requests from the page as
//! console messages starting with [`MARKER`]; this module decodes them with rodio
//! (WAV/MP3/Ogg Vorbis/FLAC) and plays them on the default output device (WASAPI on
//! Windows). The output device is opened lazily on the first sound, so silent overlays never
//! touch the audio stack.
//!
//! Element ids are unique per document (the shim prefixes them), and every `play` carries a
//! token: a sound that ends reports `(id, token)`, so a report that crosses a newer `play` of
//! the same element is recognised as stale on both sides.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;

use base64::Engine;
use rodio::source::EmptyCallback;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player};
use serde::Deserialize;

use crate::app::Event;

pub const SHIM: &str = include_str!("audio_shim.js");
pub const MARKER: &str = "\u{1}browsingway-audio:";
const MAX_SOUND_BYTES: usize = 32 * 1024 * 1024;
/// Total size of the loaded sound files kept; the oldest are dropped beyond it.
const MAX_CLIP_BYTES: usize = 64 * 1024 * 1024;

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Command {
    Load { src: String, data: String },
    Play {
        id: String,
        token: u32,
        src: String,
        volume: f32,
        #[serde(rename = "loop")]
        looping: bool,
        /// Start from the beginning even if the element's sound is paused (`currentTime = 0`).
        #[serde(default)]
        restart: bool,
    },
    Pause { id: String },
    Volume { id: String, volume: f32 },
}

/// Parses a console message; `None` if it is not an audio bridge message.
pub fn parse(message: &str) -> Option<Result<Command, String>> {
    let payload = &message[message.find(MARKER)? + MARKER.len()..];
    Some(serde_json::from_str(payload).map_err(|e| e.to_string()))
}

/// Loaded sound files by URL, oldest dropped first beyond [`MAX_CLIP_BYTES`]. Playing sounds
/// hold their own reference, so dropping a clip never cuts one off.
#[derive(Default)]
struct ClipCache {
    clips: HashMap<String, Arc<[u8]>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl ClipCache {
    fn get(&self, src: &str) -> Option<Arc<[u8]>> {
        self.clips.get(src).cloned()
    }

    /// Adds a clip; returns the URLs dropped to make room (never the new one).
    fn insert(&mut self, src: String, clip: Arc<[u8]>) -> Vec<String> {
        if let Some(old) = self.clips.remove(&src) {
            self.bytes -= old.len();
            self.order.retain(|known| known != &src);
        }
        self.bytes += clip.len();
        self.order.push_back(src.clone());
        self.clips.insert(src, clip);

        let mut dropped = Vec::new();
        while self.bytes > MAX_CLIP_BYTES && self.order.len() > 1 {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(clip) = self.clips.remove(&oldest) {
                self.bytes -= clip.len();
            }
            dropped.push(oldest);
        }
        dropped
    }
}

struct Sound {
    player: Player,
    src: String,
    volume: f32,
    /// The token of the `play` that started or last resumed it; read when it ends.
    token: Arc<AtomicU32>,
}

pub struct Audio {
    output: Option<MixerDeviceSink>,
    output_failed: bool,
    clips: ClipCache,
    sounds: HashMap<String, Sound>,
    muted: bool,
    /// Receives an [`Event::AudioEnded`] for every sound that finished playing.
    ended: Sender<Event>,
}

impl Audio {
    pub fn new(muted: bool, ended: Sender<Event>) -> Self {
        Self { output: None, output_failed: false, clips: ClipCache::default(), sounds: HashMap::new(), muted, ended }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        for sound in self.sounds.values() {
            sound.player.set_volume(self.gain(sound.volume));
        }
    }

    /// Applies a command from the page; returns the URLs of sound files no longer kept (the page
    /// must load them again before playing them).
    pub fn handle(&mut self, command: Command) -> Vec<String> {
        match command {
            Command::Load { src, data } => match base64::engine::general_purpose::STANDARD.decode(data) {
                Ok(bytes) if bytes.len() <= MAX_SOUND_BYTES => return self.clips.insert(src, bytes.into()),
                Ok(_) => log::warn!("sound {src} is too large"),
                Err(error) => log::warn!("sound {src}: {error}"),
            },
            Command::Play { id, token, src, volume, looping, restart } => self.play(id, token, &src, volume, looping, restart),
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
        Vec::new()
    }

    /// Stops every sound: the page that started them is gone (navigation or reload).
    pub fn stop_all(&mut self) {
        self.sounds.clear();
    }

    fn play(&mut self, id: String, token: u32, src: &str, volume: f32, looping: bool, restart: bool) {
        let gain = self.gain(volume);
        // Resume a paused sound instead of restarting it, unless its source changed or the page
        // asked to start over.
        if let Some(sound) = self.sounds.get_mut(&id)
            && !restart
            && sound.src == src
            && sound.player.is_paused()
            && !sound.player.empty()
        {
            sound.token.store(token, Ordering::Relaxed);
            sound.volume = volume;
            sound.player.set_volume(gain);
            sound.player.play();
            return;
        }
        let Some(clip) = self.clips.get(src) else {
            log::warn!("play of unknown sound {src}");
            return self.finished(id, token);
        };
        let source = match Decoder::new(Cursor::new(clip)) {
            Ok(source) => source,
            Err(error) => {
                log::warn!("cannot decode {src}: {error}");
                return self.finished(id, token);
            }
        };
        let Some(output) = self.output() else {
            // No audio device: let the page's "ended" handlers run anyway.
            return self.finished(id, token);
        };
        let player = Player::connect_new(output.mixer());
        player.set_volume(gain);
        let token = Arc::new(AtomicU32::new(token));
        if looping {
            use rodio::Source;
            player.append(source.repeat_infinite());
        } else {
            player.append(source);
            let (ended, id, token) = (self.ended.clone(), id.clone(), token.clone());
            player.append(EmptyCallback::new(Box::new(move || {
                let _ = ended.send(Event::AudioEnded { id: id.clone(), token: token.load(Ordering::Relaxed) });
            })));
        }
        // Replacing an older sound with the same id drops (stops) it.
        self.sounds.insert(id, Sound { player, src: src.to_owned(), volume, token });
    }

    fn finished(&self, id: String, token: u32) {
        let _ = self.ended.send(Event::AudioEnded { id, token });
    }

    /// Drops a finished sound, unless the element has played again since (a stale report).
    pub fn forget(&mut self, id: &str, token: u32) {
        if self.sounds.get(id).is_some_and(|sound| sound.token.load(Ordering::Relaxed) == token) {
            self.sounds.remove(id);
        }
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
        let message =
            format!("{MARKER}{{\"op\":\"play\",\"id\":\"d1-3\",\"token\":7,\"src\":\"https://x/a.mp3\",\"volume\":0.5,\"loop\":true}}");
        assert_eq!(
            parse(&message),
            Some(Ok(Command::Play {
                id: "d1-3".into(),
                token: 7,
                src: "https://x/a.mp3".into(),
                volume: 0.5,
                looping: true,
                restart: false
            }))
        );
        assert_eq!(parse("hello"), None);
        assert!(matches!(parse(&format!("{MARKER}{{bad")), Some(Err(_))));
    }

    #[test]
    fn muting_and_unknown_sounds_are_harmless() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut audio = Audio::new(true, tx);
        assert_eq!(audio.gain(0.7), 0.0);
        audio.handle(Command::Play { id: "a-1".into(), token: 4, src: "missing".into(), volume: 1.0, looping: false, restart: false });
        // An unknown sound ends at once, with the token of its play.
        assert!(matches!(rx.try_recv(), Ok(Event::AudioEnded { id, token: 4 }) if id == "a-1"));
        audio.handle(Command::Pause { id: "a-1".into() });
        audio.set_muted(false);
        assert_eq!(audio.gain(1.5), 1.0);
    }

    #[test]
    fn clip_cache_drops_the_oldest_beyond_its_budget() {
        let mut cache = ClipCache::default();
        let clip = |mb: usize| -> Arc<[u8]> { vec![0u8; mb * 1024 * 1024].into() };
        assert!(cache.insert("a".into(), clip(30)).is_empty());
        assert!(cache.insert("b".into(), clip(30)).is_empty());
        // Reloading a known URL replaces it instead of counting it twice.
        assert!(cache.insert("a".into(), clip(30)).is_empty());
        assert_eq!(cache.insert("c".into(), clip(30)), vec!["b".to_owned()]);
        assert!(cache.get("b").is_none() && cache.get("a").is_some() && cache.get("c").is_some());
        assert_eq!(cache.bytes, 60 * 1024 * 1024);
        // A single clip over the budget is still kept.
        assert_eq!(cache.insert("huge".into(), clip(65)), vec!["a".to_owned(), "c".to_owned()]);
        assert!(cache.get("huge").is_some());
    }
}
