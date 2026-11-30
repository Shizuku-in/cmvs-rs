//! CMV full-screen player state, commands, and frame timing.
// The full-screen player at engine +4472 (0x38-byte object, constructor 0x1400375e0) is
// driven by 0x20c0 (open and play), 0x20c1 (stop) and 0x20c2 (current frame). It opens a
// CMV6 file below the 0x2015 video directory, starts the Ogg soundtrack on audio device
// channel 2 and advances one frame index per decoded frame.
use super::{MovieHost, MovieSource};
use crate::{
    format::cmv::CmvIndex,
    host::audio::{AudioBackend, AudioRequest, AudioSettings, MovieAudioClock},
    vm::cvns::cmd::MOVIE_PLAY as CVNS_MOVIE_PLAY,
    vm::dispatch::{Call, Flow},
    vm::evaluate::error,
};
use std::error::Error;

/// Active full-screen CMV movie playback state.
// Engine +4472 player while a movie runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movie {
    pub path: Vec<u8>,
    pub index: CmvIndex,
    /// Current playback frame index (starts at `0` when the movie opens, even when frame decoding
    /// is disabled or [`Self::image`] is `None`).
    // +44: frame index reported by 0x20c2.
    pub frame: u32,
    /// Monotonic playback timestamp in milliseconds (updated from [`MovieAudioClock::Playing`] when
    /// active, or accumulated from frame `delta_ms` as a fallback).
    pub elapsed: u32,
    /// Decoded RGBA pixels for [`Self::frame`] if that frame was decoded, or `None` if it was
    /// opened or advanced without decoding.
    ///
    /// Toggling [`MovieHost::set_decode_frames`] affects subsequent opens and frame advances; it
    /// does not clear or retroactively populate the current frame's image.
    pub image: Option<crate::render::raster::RgbaImage>,
}

impl Movie {
    /// 0x140037bb0 maps a soundtrack position in ms to a frame; rates of 100 or more use
    /// doubles. Decode mode +4 = (+1636 = 0) % 3 skips no frames.
    fn target(&self) -> u32 {
        self.target_at(self.elapsed)
    }
    fn target_at(&self, elapsed: u32) -> u32 {
        let (rate, time) = (self.index.header.rate, self.index.header.rate_time);
        if rate < 100 {
            elapsed.wrapping_mul(rate) / 1000 / time
        } else {
            (f64::from(rate as i32) / 1000.0 / f64::from(time as i32) * f64::from(elapsed as i32))
                as i32 as u32
        }
    }
}

impl MovieHost {
    /// A soundtrack supplies an absolute playback clock. Silent CVNS movies advance by
    /// frame delta until they reach the container's frame limit.
    pub(super) fn advance_cmv_with_clock(
        &mut self,
        delta_ms: u32,
        clock: Option<MovieAudioClock>,
        source: &mut dyn MovieSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(movie) = &self.player else {
            return Ok(());
        };
        let clock = clock.filter(|_| !(self.player_modal && movie.index.header.audio_flag == 0));
        if clock == Some(MovieAudioClock::Ended) {
            self.player = None;
            self.cmv_reader = None;
            self.cmv_prefetch = None;
            self.player_modal = false;
            return Ok(());
        }
        let elapsed = match clock {
            Some(MovieAudioClock::Playing { position_ms }) => position_ms.max(movie.elapsed),
            _ => movie.elapsed.saturating_add(delta_ms),
        };
        let target = movie.target_at(elapsed);
        let image = if target > movie.frame
            && target < movie.index.header.max_sequence
            && self.decode_frames
        {
            if let Some(prefetch) = &mut self.cmv_prefetch {
                Some(prefetch.take(target)?)
            } else {
                let decoded = match &mut self.cmv_reader {
                    Some(reader) => movie.index.decode_frame_with_threads(
                        &mut *reader.0,
                        target,
                        self.decode_threads,
                    )?,
                    None => source.frame(&movie.path, &movie.index, target)?,
                };
                Some(decoded.into_frame())
            }
        } else {
            None
        };
        if target >= movie.index.header.max_sequence {
            self.player = None;
            self.cmv_reader = None;
            self.cmv_prefetch = None;
            self.player_modal = false;
            return Ok(());
        }
        let movie = self.player.as_mut().expect("checked active player");
        movie.elapsed = elapsed;
        if target > movie.frame {
            movie.frame = target;
            movie.image = None;
        }
        if let Some(image) = image {
            movie.image = Some(image);
        }
        Ok(())
    }

    pub(crate) fn stop_player(
        &mut self,
        backend: &mut dyn AudioBackend,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.player.is_some() {
            backend.stop_movie_audio()?;
        }
        self.player = None;
        self.cmv_reader = None;
        self.cmv_prefetch = None;
        self.player_modal = false;
        Ok(())
    }

    pub(crate) fn handle_player(
        &mut self,
        call: &mut Call<'_>,
        source: &mut dyn MovieSource,
        settings: AudioSettings,
        backend: &mut dyn AudioBackend,
    ) -> Result<Flow, Box<dyn Error + Send + Sync>> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        match command {
            0xc0 | CVNS_MOVIE_PLAY => {
                let modal = command == CVNS_MOVIE_PLAY;
                let raw = call.argument(4, "movie name")?;
                let name = call.vm.resolve_string(raw)?;
                let (opened, mut reader) = match source.open_stream(&name)? {
                    Some((opened, reader)) => (Some(opened), reader),
                    None => (None, None),
                };
                let image = if self.decode_frames {
                    match (&opened, &mut reader) {
                        (Some((_, index)), Some(r)) => Some(
                            index
                                .decode_frame_with_threads(&mut **r, 0, self.decode_threads)?
                                .into_frame(),
                        ),
                        (Some((path, index)), None) => {
                            Some(source.frame(path, index, 0)?.into_frame())
                        }
                        (None, _) => None,
                    }
                } else {
                    None
                };
                if let Some((path, index)) = &opened {
                    if modal && index.header.audio_flag == 0 {
                        // cvns-20090203 0x43e760 skips soundtrack setup when header +40 == 0.
                        backend.stop_movie_audio()?;
                    } else if let Some(audio) = index.audio() {
                        backend.play_movie_audio(&AudioRequest::PlayMovieAudio {
                            path: path.clone(),
                            offset: audio.file_offset(&index.header),
                            size: audio.stored_size,
                            volume: settings.master.wrapping_mul(settings.movie) >> 8,
                        })?;
                    } else {
                        // 0x1400397e0/0x1400397b0 fetch the soundtrack; a CMV without one is the
                        // MOG_INputMemory crash RxCMVS notes, so it is rejected here.
                        return Err(error(pc, op, "CMV without an Ogg soundtrack").into());
                    }
                } else {
                    // The failed player is destroyed at once; its destructor stops channel 2
                    // (the open stored the device pointer first).
                    backend.stop_movie_audio()?;
                }
                let flow = call.finish(if modal { 0xc004 } else { 0x4004 })?;
                call.vm
                    .state_mut()
                    .set_system_integer(0, u32::from(opened.is_some()))
                    .expect("slot 0 exists");
                self.player = opened.map(|(path, index)| Movie {
                    path,
                    index,
                    frame: 0,
                    elapsed: 0,
                    image,
                });
                self.cmv_prefetch = None;
                self.cmv_reader = None;
                if let (Some(movie), Some(r)) = (&self.player, reader) {
                    if self.decode_frames
                        && movie.index.header.max_sequence > 1
                        && let Some(scene_prefetch) = &self.prefetch
                    {
                        match super::prefetch::CmvPrefetch::spawn(
                            scene_prefetch.on_thread_start(),
                            r,
                            movie.index.clone(),
                            self.decode_threads,
                            1,
                        ) {
                            Ok(prefetch) => self.cmv_prefetch = Some(prefetch),
                            Err(r) => self.cmv_reader = Some(super::CmvReader(r)),
                        }
                    } else {
                        self.cmv_reader = Some(super::CmvReader(r));
                    }
                }
                self.player_modal = modal && self.player.is_some();
                Ok(flow)
            }
            0xc1 => {
                self.stop_player(backend)?;
                call.finish(0x4000).map_err(Into::into)
            }
            0xc2 => {
                let frame = self.player.as_ref().map_or(u32::MAX, |movie| movie.frame);
                let flow = call.finish(0x4000)?;
                call.vm
                    .state_mut()
                    .set_system_integer(0, frame)
                    .expect("slot 0 exists");
                Ok(flow)
            }
            _ => Err(error(pc, op, "movie player command is not implemented").into()),
        }
    }

    /// Advances the active full-screen CMV movie clock by `delta_ms` without decoding frames.
    ///
    /// Has no effect on MGV playback (use [`Self::advance_decoded`] or [`Self::advance_with_clock`]).
    /// Advancing to a new frame clears [`Movie::image`] to `None`; when the target frame index
    /// reaches or exceeds `max_sequence`, the CMV player ends and is cleared without issuing a
    /// soundtrack stop request.
    // Main loop 0x14000e4a4 -> 0x140037bb0; soundtrack has already ended so no stop request is needed.
    pub fn advance(&mut self, delta_ms: u32) {
        let Some(movie) = &mut self.player else {
            return;
        };
        movie.elapsed = movie.elapsed.saturating_add(delta_ms);
        let target = movie.target();
        if target <= movie.frame {
            return;
        }
        if target >= movie.index.header.max_sequence {
            self.player = None;
            self.cmv_reader = None;
            self.cmv_prefetch = None;
            self.player_modal = false;
        } else {
            movie.frame = target;
            movie.image = None;
        }
    }
}
