// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// Previous Author: Kostya Shishkov <kostya.shiskov@gmail.com>
//
// This source file includes code originally written for the NihAV
// project. With the author's permission, it has been relicensed for,
// and ported to the Symphonia project.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! AAC-LC decoder (ISO/IEC 13818-7 and ISO/IEC 14496-3).

#![allow(clippy::excessive_precision)]
#![allow(clippy::needless_range_loop)]

use crate::bits::{BitReaderLtr, FiniteBitStream, ReadBitsLtr};
use crate::{Result, unsupported_error};

mod codebooks;
mod common;
mod cpe;
mod dsp;
mod ics;
mod window;

use common::*;

/// MPEG-4 audio object types that matter to this decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioObjectType {
    Main,
    Lc,
    Ssr,
    Ltp,
    Other(u32),
}

/// The parts of the MPEG-4 AudioSpecificConfig this decoder needs.
#[derive(Clone, Debug)]
pub struct AudioSpecificConfig {
    pub object_type: AudioObjectType,
    /// Sample rate of the AAC core.
    pub sample_rate: u32,
    /// Number of channels (from the channel configuration).
    pub channels: usize,
    /// Frame length (1024 or 960).
    pub samples: usize,
    pub sbr_present: bool,
}

fn read_object_type(bs: &mut BitReaderLtr<'_>) -> Result<u32> {
    let t = bs.read_bits_leq32(5)?;
    Ok(if t == 31 { 32 + bs.read_bits_leq32(6)? } else { t })
}

fn read_sample_rate(bs: &mut BitReaderLtr<'_>) -> Result<u32> {
    const RATES: [u32; 13] =
        [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    match bs.read_bits_leq32(4)? {
        i @ 0..=12 => Ok(RATES[i as usize]),
        15 => Ok(bs.read_bits_leq32(24)?),
        _ => crate::decode_error("aac: invalid sample rate index"),
    }
}

impl AudioSpecificConfig {
    pub fn read(buf: &[u8]) -> Result<AudioSpecificConfig> {
        let mut bs = BitReaderLtr::new(buf);
        let mut ot = read_object_type(&mut bs)?;
        let sample_rate = read_sample_rate(&mut bs)?;
        if sample_rate == 0 {
            return crate::decode_error("aac: a sample rate of 0 is invalid");
        }
        let channels = bs.read_bits_leq32(4)? as usize;
        let mut sbr_present = false;
        if ot == 5 || ot == 29 {
            // Explicit SBR/PS signalling: extension sample rate, then the core object type.
            sbr_present = true;
            let _ext_rate = read_sample_rate(&mut bs)?;
            ot = read_object_type(&mut bs)?;
        }
        let object_type = match ot {
            1 => AudioObjectType::Main,
            2 => AudioObjectType::Lc,
            3 => AudioObjectType::Ssr,
            4 => AudioObjectType::Ltp,
            o => AudioObjectType::Other(o),
        };
        let mut samples = 1024;
        if matches!(object_type, AudioObjectType::Lc | AudioObjectType::Main | AudioObjectType::Ssr | AudioObjectType::Ltp) {
            let short_frame = bs.read_bool()?;
            samples = if short_frame { 960 } else { 1024 };
        }
        if channels == 0 {
            return unsupported_error("aac: program config element");
        }
        Ok(AudioSpecificConfig { object_type, sample_rate, channels, samples, sbr_present })
    }
}

/// Advanced Audio Coding (AAC) decoder.
///
/// Implements a decoder for Advanced Audio Decoding Low-Complexity (AAC-LC) as defined in
/// ISO/IEC 13818-7 and ISO/IEC 14496-3.
pub struct AacDecoder {
    pub asc: AudioSpecificConfig,
    pairs: Vec<cpe::ChannelPair>,
    dsp: dsp::Dsp,
    sbinfo: GASubbandInfo,
    /// Planar output, one 1024-sample plane per channel.
    planes: Vec<Vec<f32>>,
}

impl AacDecoder {
    /// Creates a decoder from an AudioSpecificConfig (the esds decoder-specific info).
    pub fn try_new(asc_buf: &[u8]) -> Result<Self> {
        if asc_buf.len() < 2 {
            return crate::decode_error("aac: audio specific config too short");
        }
        let asc = AudioSpecificConfig::read(asc_buf)?;

        // Check complexity. SBR/PS streams are decoded as their AAC-LC core.
        if asc.object_type != AudioObjectType::Lc || asc.channels > 2 || asc.samples != 1024 {
            return unsupported_error("aac: only AAC-LC (mono/stereo, 1024-sample frames)");
        }

        let sbinfo = GASubbandInfo::find(asc.sample_rate);
        let planes = vec![vec![0.0; asc.samples]; asc.channels];

        Ok(AacDecoder { asc, pairs: Vec::new(), dsp: dsp::Dsp::new(), sbinfo, planes })
    }

    /// Resets the decoder state (after a seek).
    pub fn reset(&mut self) {
        for pair in self.pairs.iter_mut() {
            pair.reset();
        }
    }

    /// Decodes a packet, appending interleaved samples to `out`. Returns the number of frames.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<usize> {
        for p in self.planes.iter_mut() {
            p.fill(0.0);
        }
        let mut bs = BitReaderLtr::new(data);
        self.decode_ga(&mut bs)?;
        let n = self.asc.samples;
        out.reserve(n * self.planes.len());
        for i in 0..n {
            for p in self.planes.iter() {
                out.push(p[i]);
            }
        }
        Ok(n)
    }

    fn set_pair(&mut self, pair_no: usize, channel: usize, pair: bool) -> Result<()> {
        if self.pairs.len() <= pair_no {
            self.pairs.push(cpe::ChannelPair::new(pair, channel, self.sbinfo));
        }
        else {
            validate!(self.pairs[pair_no].channel == channel);
            validate!(self.pairs[pair_no].is_pair == pair);
        }

        let max_channels = self.asc.channels;
        validate!(if pair { channel + 1 } else { channel } < max_channels);

        Ok(())
    }

    fn decode_ga(&mut self, bs: &mut BitReaderLtr<'_>) -> Result<()> {
        let mut cur_pair = 0;
        let mut cur_ch = 0;
        while bs.bits_left() > 3 {
            let id = bs.read_bits_leq32(3)?;

            match id {
                0 => {
                    // ID_SCE
                    let _tag = bs.read_bits_leq32(4)?;
                    self.set_pair(cur_pair, cur_ch, false)?;
                    self.pairs[cur_pair].decode_ga_sce(bs, self.asc.object_type)?;
                    cur_pair += 1;
                    cur_ch += 1;
                }
                1 => {
                    // ID_CPE
                    let _tag = bs.read_bits_leq32(4)?;
                    self.set_pair(cur_pair, cur_ch, true)?;
                    self.pairs[cur_pair].decode_ga_cpe(bs, self.asc.object_type)?;
                    cur_pair += 1;
                    cur_ch += 2;
                }
                2 => {
                    // ID_CCE
                    return unsupported_error("aac: coupling channel element");
                }
                3 => {
                    // ID_LFE
                    let _tag = bs.read_bits_leq32(4)?;
                    self.set_pair(cur_pair, cur_ch, false)?;
                    self.pairs[cur_pair].decode_ga_sce(bs, self.asc.object_type)?;
                    cur_pair += 1;
                    cur_ch += 1;
                }
                4 => {
                    // ID_DSE
                    let _id = bs.read_bits_leq32(4)?;
                    let align = bs.read_bool()?;
                    let mut count = bs.read_bits_leq32(8)?;
                    if count == 255 {
                        count += bs.read_bits_leq32(8)?;
                    }
                    if align {
                        bs.realign(); // ????
                    }
                    bs.ignore_bits(count * 8)?; // no SBR payload or such
                }
                5 => {
                    // ID_PCE
                    return unsupported_error("aac: program config");
                }
                6 => {
                    // ID_FIL
                    let mut count = bs.read_bits_leq32(4)? as usize;
                    if count == 15 {
                        count += bs.read_bits_leq32(8)? as usize;
                        count -= 1;
                    }

                    // Check if the ID_FIL element contains SBR data. Note that ID_FIL elements with
                    // SBR data may not contain other extension payloads.
                    if count > 0 {
                        let ext_type = bs.read_bits_leq32(4)?;

                        match ext_type {
                            // EXT_SBR_DATA (0xd)
                            // EXT_SBR_DATA_CRC (0xe)
                            0xd | 0xe => self.asc.sbr_present = true,
                            // EXT_FILL (0x0)
                            // EXT_FILL_DATA (0x1)
                            // EXT_DATA_ELEMENT (0x2)
                            // EXT_DYNAMIC_RANGE (0xb)
                            // EXT_SAC_DATA (0xc)
                            _ => (),
                        }

                        // Ignore extension payload(s).
                        bs.ignore_bits(4)?;
                        for _ in 0..count - 1 {
                            bs.ignore_bits(8)?;
                        }
                    }
                }
                7 => {
                    // ID_TERM
                    break;
                }
                _ => unreachable!(),
            };
        }
        let rate_idx = GASubbandInfo::find_idx(self.asc.sample_rate);
        for pair in 0..cur_pair {
            self.pairs[pair].synth_audio(&mut self.dsp, &mut self.planes, rate_idx);
        }
        Ok(())
    }
}
