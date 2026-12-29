//! TASK-008 Part B (feature `sim-audio`): deterministic frame-clocked audio backend wrapping
//! Ruffle's built-in `AudioMixer` with zero changes to `vendor/ruffle`.
//!
//! Design (SNAPSHOT_RFC §4 / GAMEPLAN §4 / ASTRA_TASK007_REPLY §2):
//! - Stereo 44,100 Hz `AudioMixer` running entirely inside WASM linear memory (no threads, no
//!   wall-clock timer, no host audio device imports).
//! - Sample count per `step_frame()` is computed from deterministic integer frame accumulation:
//!   `((f + 1) * 44100 * 256 / fps_256) - (f * 44100 * 256 / fps_256)` (exact 1,470 stereo
//!   sample frames = 2,940 `f32` samples per step at 30 Hz).
//! - `AudioMixer::mix::<f32>()` runs into an internal scratch buffer on EVERY step (including
//!   resimulated rollback frames) so decoders, resamplers, envelopes, `CircBuf`, and
//!   `SoundChannel.position` advance identically.
//! - During resimulation (`suppress_output = true`), the host-facing `emitted_pcm` length is set
//!   to 0 so duplicate audio is never emitted to the output device; on live frames
//!   (`suppress_output = false`), `emitted_pcm` receives the exact mixed PCM slice, matching
//!   uninterrupted playback bit-for-bit.

use std::time::Duration;

use ruffle_core::FloatDuration;
use ruffle_core::backend::audio::{
    AudioBackend, AudioMixer, DecodeError, RegisterError, SoundHandle, SoundInstanceHandle,
    SoundStreamInfo, SoundTransform, Substream, swf,
};
use ruffle_core::tag_utils::SwfSlice;

use crate::fnv1a;

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: u8 = 2;

pub struct SimAudio {
    mixer: AudioMixer,
    playing: bool,
    mixing_enabled: bool,
    suppress_output: bool,
    frame_rate: f64,
    frame_index: u64,
    total_samples_mixed: u64,
    total_nonzero_frames: u64,
    registered_sounds: u64,
    registered_mp3s: u64,
    started_sounds: u64,
    started_streams: u64,
    started_substreams: u64,
    scratch: Vec<f32>,
    emitted_pcm: Vec<f32>,
    emitted_len: usize,
    last_frame_samples: usize,
    last_nonzero_samples: usize,
    last_pcm_hash: u64,
    last_peak_abs: f32,
}

impl SimAudio {
    pub fn new() -> Self {
        Self {
            mixer: AudioMixer::new(CHANNELS, SAMPLE_RATE),
            playing: true,
            mixing_enabled: true,
            suppress_output: false,
            frame_rate: 30.0,
            frame_index: 0,
            total_samples_mixed: 0,
            total_nonzero_frames: 0,
            registered_sounds: 0,
            registered_mp3s: 0,
            started_sounds: 0,
            started_streams: 0,
            started_substreams: 0,
            scratch: Vec::with_capacity(4096),
            emitted_pcm: Vec::with_capacity(4096),
            emitted_len: 0,
            last_frame_samples: 0,
            last_nonzero_samples: 0,
            last_pcm_hash: 0xcbf29ce484222325,
            last_peak_abs: 0.0,
        }
    }

    pub fn set_mixing_enabled(&mut self, on: bool) {
        self.mixing_enabled = on;
    }

    pub fn set_suppress_output(&mut self, suppress: bool) {
        self.suppress_output = suppress;
    }

    pub fn emitted_pcm_ptr(&self) -> *const f32 {
        self.emitted_pcm.as_ptr()
    }

    /// Number of `f32` samples emitted on the last step (0 when `suppress_output` was true).
    pub fn emitted_pcm_len(&self) -> usize {
        self.emitted_len
    }

    pub fn last_pcm_hash(&self) -> u64 {
        self.last_pcm_hash
    }

    pub fn stats_json(&self) -> String {
        format!(
            "{{\"sample_rate\":{},\"channels\":{},\"playing\":{},\"mixing_enabled\":{},\"suppress_output\":{},\"frame_index\":{},\"total_samples_mixed\":{},\"total_nonzero_frames\":{},\"registered_sounds\":{},\"registered_mp3s\":{},\"started_sounds\":{},\"started_streams\":{},\"started_substreams\":{},\"last_frame_samples\":{},\"last_nonzero_samples\":{},\"emitted_len\":{},\"last_peak_abs\":{:.6},\"last_pcm_hash\":\"{:016x}\"}}",
            SAMPLE_RATE,
            CHANNELS,
            self.playing,
            self.mixing_enabled,
            self.suppress_output,
            self.frame_index,
            self.total_samples_mixed,
            self.total_nonzero_frames,
            self.registered_sounds,
            self.registered_mp3s,
            self.started_sounds,
            self.started_streams,
            self.started_substreams,
            self.last_frame_samples,
            self.last_nonzero_samples,
            self.emitted_len,
            self.last_peak_abs,
            self.last_pcm_hash,
        )
    }

    fn samples_for_frame(&self, f: u64) -> usize {
        let fps_256 = (self.frame_rate * 256.0).round().max(1.0) as u64;
        let num = u128::from(SAMPLE_RATE) * 256;
        let den = u128::from(fps_256);
        let prev = (u128::from(f) * num) / den;
        let next = (u128::from(f + 1) * num) / den;
        (next - prev) as usize
    }
}

impl Default for SimAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for SimAudio {
    #[inline]
    fn register_sound(&mut self, swf_sound: &swf::Sound) -> Result<SoundHandle, RegisterError> {
        let r = self.mixer.register_sound(swf_sound)?;
        self.registered_sounds += 1;
        Ok(r)
    }

    #[inline]
    fn register_mp3(&mut self, data: &[u8]) -> Result<SoundHandle, DecodeError> {
        let r = self.mixer.register_mp3(data)?;
        self.registered_mp3s += 1;
        Ok(r)
    }

    #[inline]
    fn start_stream(
        &mut self,
        clip_data: SwfSlice,
        stream_info: &swf::SoundStreamHead,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        let r = self.mixer.start_stream(clip_data, stream_info)?;
        self.started_streams += 1;
        Ok(r)
    }

    #[inline]
    fn start_sound(
        &mut self,
        sound_handle: SoundHandle,
        settings: &swf::SoundInfo,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        let r = self.mixer.start_sound(sound_handle, settings)?;
        self.started_sounds += 1;
        Ok(r)
    }

    #[inline]
    fn start_substream(
        &mut self,
        stream_data: Substream,
        stream_info: &SoundStreamInfo,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        let r = self.mixer.start_substream(stream_data, stream_info)?;
        self.started_substreams += 1;
        Ok(r)
    }

    #[inline]
    fn stop_sound(&mut self, sound: SoundInstanceHandle) {
        self.mixer.stop_sound(sound);
    }

    #[inline]
    fn stop_all_sounds(&mut self) {
        self.mixer.stop_all_sounds();
    }

    #[inline]
    fn get_sound_position(&self, instance: SoundInstanceHandle) -> Option<f64> {
        self.mixer.get_sound_position(instance)
    }

    #[inline]
    fn get_sound_duration(&self, sound: SoundHandle) -> Option<FloatDuration> {
        self.mixer.get_sound_duration(sound)
    }

    #[inline]
    fn get_sound_size(&self, sound: SoundHandle) -> Option<u32> {
        self.mixer.get_sound_size(sound)
    }

    #[inline]
    fn get_sound_format(&self, sound: SoundHandle) -> Option<&swf::SoundFormat> {
        self.mixer.get_sound_format(sound)
    }

    #[inline]
    fn set_sound_transform(&mut self, instance: SoundInstanceHandle, transform: SoundTransform) {
        self.mixer.set_sound_transform(instance, transform);
    }

    #[inline]
    fn get_sound_peak(&mut self, instance: SoundInstanceHandle) -> Option<[f32; 2]> {
        self.mixer.get_sound_peak(instance)
    }

    #[inline]
    fn volume(&self) -> f32 {
        self.mixer.volume()
    }

    #[inline]
    fn set_volume(&mut self, volume: f32) {
        self.mixer.set_volume(volume);
    }

    #[inline]
    fn get_sample_history(&self) -> [[f32; 2]; 1024] {
        self.mixer.get_sample_history()
    }

    fn play(&mut self) {
        self.playing = true;
    }

    fn pause(&mut self) {
        self.playing = false;
    }

    fn set_frame_rate(&mut self, frame_rate: f64) {
        if frame_rate.is_finite() && frame_rate > 0.0 {
            self.frame_rate = frame_rate;
        }
    }

    fn position_resolution(&self) -> Option<Duration> {
        let fps = if self.frame_rate.is_finite() && self.frame_rate > 0.0 {
            self.frame_rate
        } else {
            30.0
        };
        Some(Duration::from_secs_f64(1.0 / fps))
    }

    fn tick(&mut self) {
        let frames = self.samples_for_frame(self.frame_index);
        self.frame_index += 1;
        let needed = frames * usize::from(CHANNELS);
        self.last_frame_samples = frames;

        if !self.playing || !self.mixing_enabled || needed == 0 {
            self.last_nonzero_samples = 0;
            self.last_peak_abs = 0.0;
            self.last_pcm_hash = 0xcbf29ce484222325;
            self.emitted_len = 0;
            return;
        }

        self.scratch.resize(needed, 0.0);
        self.scratch.fill(0.0);
        self.mixer.mix::<f32>(&mut self.scratch);

        let mut h = 0xcbf29ce484222325u64;
        let mut nonzero = 0usize;
        let mut peak = 0.0f32;
        for &s in &self.scratch {
            let canon = if s == 0.0 { 0.0f32 } else { s };
            let a = canon.abs();
            if a > 0.0 {
                nonzero += 1;
                if a > peak {
                    peak = a;
                }
            }
            h = fnv1a(&canon.to_le_bytes(), h);
        }

        self.total_samples_mixed += frames as u64;
        if nonzero > 0 {
            self.total_nonzero_frames += 1;
        }
        self.last_nonzero_samples = nonzero;
        self.last_peak_abs = peak;
        self.last_pcm_hash = h;

        if self.suppress_output {
            self.emitted_len = 0;
        } else {
            self.emitted_pcm.resize(needed, 0.0);
            self.emitted_pcm.copy_from_slice(&self.scratch);
            self.emitted_len = needed;
        }
    }
}
