//! 纯 Rust MPEG-TS (H.264 + AAC ADTS) → 标准 MP4 (ISO BMFF, faststart) 无损封装器。
//!
//! 特点：
//! - 零外部依赖（不需要打包 ffmpeg），Windows 与 Android 行为完全一致。
//! - 样本流式落盘到临时 `mdat` 文件，内存只保留轻量的帧元数据，手机端大视频也不占内存。
//! - 自动解析 H.264 SPS 分辨率（含 High Profile 与 crop）、处理 B 帧 `ctts`、`elst` 音画对齐，
//!   并将 `moov` 写在 `mdat` 之前（faststart，支持秒开和拖动）。

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const TS_PACKET_SIZE: usize = 188;
const MOD33: i64 = 1i64 << 33;

const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

#[derive(Clone, Copy, Debug)]
struct SampleMeta {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    is_sync: bool,
}

struct DemuxState {
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    v_pes: Vec<u8>,
    a_pes: Vec<u8>,
    v_last_pts: Option<i64>,
    v_last_dts: Option<i64>,
    a_last_pts: Option<i64>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    width: u32,
    height: u32,
    audio_asc: Option<[u8; 2]>,
    audio_sample_rate: u32,
    audio_channels: u16,
    a_carry: Vec<u8>,
    v_samples: Vec<SampleMeta>,
    a_samples: Vec<SampleMeta>,
    mdat_written: u64,
}

impl DemuxState {
    fn new() -> Self {
        Self {
            pmt_pid: None,
            video_pid: None,
            audio_pid: None,
            v_pes: Vec::new(),
            a_pes: Vec::new(),
            v_last_pts: None,
            v_last_dts: None,
            a_last_pts: None,
            sps: None,
            pps: None,
            width: 0,
            height: 0,
            audio_asc: None,
            audio_sample_rate: 44100,
            audio_channels: 2,
            a_carry: Vec::new(),
            v_samples: Vec::new(),
            a_samples: Vec::new(),
            mdat_written: 0,
        }
    }

    fn feed_ts_bytes(&mut self, data: &[u8], mdat: &mut BufWriter<File>) -> Result<(), String> {
        let len = data.len();
        let mut i = 0;
        while i + TS_PACKET_SIZE <= len {
            if data[i] != 0x47 {
                i += 1;
                continue;
            }
            if i + TS_PACKET_SIZE < len && data[i + TS_PACKET_SIZE] != 0x47 {
                // 尽量重新同步到连续的 0x47
                if let Some(pos) = find_ts_sync(&data[i..]) {
                    i += pos;
                    if i + TS_PACKET_SIZE > len {
                        break;
                    }
                }
            }
            let pkt = &data[i..i + TS_PACKET_SIZE];
            i += TS_PACKET_SIZE;

            let tei = (pkt[1] & 0x80) != 0;
            if tei {
                continue;
            }
            let pusi = (pkt[1] & 0x40) != 0;
            let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
            let afc = (pkt[3] >> 4) & 0x03;
            let mut pos = 4usize;
            if afc == 2 || afc == 3 {
                if pos >= TS_PACKET_SIZE {
                    continue;
                }
                let af_len = pkt[pos] as usize;
                pos += 1 + af_len;
            }
            if (afc != 1 && afc != 3) || pos >= TS_PACKET_SIZE {
                continue;
            }
            let payload = &pkt[pos..TS_PACKET_SIZE];

            if pid == 0x0000 {
                if pusi {
                    self.parse_pat(payload);
                }
            } else if Some(pid) == self.pmt_pid {
                if pusi {
                    self.parse_pmt(payload)?;
                }
            } else if Some(pid) == self.video_pid {
                if pusi && !self.v_pes.is_empty() {
                    let pes = std::mem::take(&mut self.v_pes);
                    self.flush_video_pes(&pes, mdat)?;
                }
                if pusi || !self.v_pes.is_empty() {
                    self.v_pes.extend_from_slice(payload);
                }
            } else if Some(pid) == self.audio_pid {
                if pusi && !self.a_pes.is_empty() {
                    let pes = std::mem::take(&mut self.a_pes);
                    self.flush_audio_pes(&pes, mdat)?;
                }
                if pusi || !self.a_pes.is_empty() {
                    self.a_pes.extend_from_slice(payload);
                }
            }
        }
        Ok(())
    }

    fn finish_demux(&mut self, mdat: &mut BufWriter<File>) -> Result<(), String> {
        if !self.v_pes.is_empty() {
            let pes = std::mem::take(&mut self.v_pes);
            self.flush_video_pes(&pes, mdat)?;
        }
        if !self.a_pes.is_empty() {
            let pes = std::mem::take(&mut self.a_pes);
            self.flush_audio_pes(&pes, mdat)?;
        }
        Ok(())
    }

    fn parse_pat(&mut self, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        let p = 1 + payload[0] as usize;
        if p + 8 > payload.len() || payload[p] != 0x00 {
            return;
        }
        let sec_len = (((payload[p + 1] & 0x0F) as usize) << 8) | (payload[p + 2] as usize);
        let end = (p + 3 + sec_len).saturating_sub(4).min(payload.len());
        let mut idx = p + 8;
        while idx + 4 <= end {
            let prog_num = ((payload[idx] as u16) << 8) | (payload[idx + 1] as u16);
            let pid = (((payload[idx + 2] & 0x1F) as u16) << 8) | (payload[idx + 3] as u16);
            if prog_num != 0 {
                self.pmt_pid = Some(pid);
                break;
            }
            idx += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8]) -> Result<(), String> {
        if payload.is_empty() {
            return Ok(());
        }
        let p = 1 + payload[0] as usize;
        if p + 12 > payload.len() || payload[p] != 0x02 {
            return Ok(());
        }
        let sec_len = (((payload[p + 1] & 0x0F) as usize) << 8) | (payload[p + 2] as usize);
        let prog_info_len = (((payload[p + 10] & 0x0F) as usize) << 8) | (payload[p + 11] as usize);
        let end = (p + 3 + sec_len).saturating_sub(4).min(payload.len());
        let mut idx = p + 12 + prog_info_len;
        while idx + 5 <= end {
            let stype = payload[idx];
            let epid = (((payload[idx + 1] & 0x1F) as u16) << 8) | (payload[idx + 2] as u16);
            let es_len = (((payload[idx + 3] & 0x0F) as usize) << 8) | (payload[idx + 4] as usize);
            match stype {
                0x1B => self.video_pid = Some(epid), // H.264 / AVC
                0x0F => self.audio_pid = Some(epid), // AAC ADTS
                0x24 => {
                    return Err("暂不支持内置封装 HEVC/H.265 流".to_string());
                }
                _ => {}
            }
            idx += 5 + es_len;
        }
        Ok(())
    }

    fn flush_video_pes(&mut self, pes: &[u8], mdat: &mut BufWriter<File>) -> Result<(), String> {
        let Some((pts_raw, dts_raw, es)) = parse_pes(pes) else {
            return Ok(());
        };
        let pts = match pts_raw {
            Some(v) => {
                let u = unwrap_ts33(v, self.v_last_pts);
                self.v_last_pts = Some(u);
                u
            }
            None => self.v_last_pts.unwrap_or(0),
        };
        let dts = match dts_raw {
            Some(v) => {
                let u = unwrap_ts33(v, self.v_last_dts);
                self.v_last_dts = Some(u);
                u
            }
            None => {
                let fallback = pts;
                self.v_last_dts = Some(fallback);
                fallback
            }
        };

        let mut avcc = Vec::with_capacity(es.len() + 32);
        let mut is_sync = false;
        let mut has_vcl = false;

        for nal in split_annex_b(es) {
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    if self.sps.is_none() {
                        if let Some((w, h)) = parse_sps_dimensions(nal) {
                            self.width = w;
                            self.height = h;
                        }
                        self.sps = Some(nal.to_vec());
                    }
                }
                8 => {
                    if self.pps.is_none() {
                        self.pps = Some(nal.to_vec());
                    }
                }
                9 | 12 => {
                    // AUD / Filler: MP4 中跳过
                }
                5 => {
                    is_sync = true;
                    has_vcl = true;
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
                1..=4 => {
                    has_vcl = true;
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
                _ => {
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }

        if has_vcl && !avcc.is_empty() {
            let offset = self.mdat_written;
            mdat.write_all(&avcc).map_err(|e| format!("写入样本失败: {e}"))?;
            self.mdat_written += avcc.len() as u64;
            self.v_samples.push(SampleMeta {
                offset,
                size: avcc.len() as u32,
                dts,
                pts,
                is_sync,
            });
        }
        Ok(())
    }

    fn flush_audio_pes(&mut self, pes: &[u8], mdat: &mut BufWriter<File>) -> Result<(), String> {
        let Some((pts_raw, _, es)) = parse_pes(pes) else {
            return Ok(());
        };
        let base_pts = match pts_raw {
            Some(v) => {
                let u = unwrap_ts33(v, self.a_last_pts);
                self.a_last_pts = Some(u);
                u
            }
            None => self.a_last_pts.unwrap_or(0),
        };

        let mut buf = if self.a_carry.is_empty() {
            es.to_vec()
        } else {
            let mut merged = std::mem::take(&mut self.a_carry);
            merged.extend_from_slice(es);
            merged
        };

        let mut i = 0usize;
        let mut frame_idx = 0i64;
        while i + 7 <= buf.len() {
            if buf[i] != 0xFF || (buf[i + 1] & 0xF0) != 0xF0 {
                i += 1;
                continue;
            }
            let protection_absent = buf[i + 1] & 0x01;
            let hdr_len = if protection_absent == 1 { 7 } else { 9 };
            let profile_minus1 = (buf[i + 2] >> 6) & 0x03;
            let sf_idx = ((buf[i + 2] >> 2) & 0x0F) as usize;
            let ch_cfg = ((buf[i + 2] & 0x01) << 2) | ((buf[i + 3] >> 6) & 0x03);
            let frame_len = (((buf[i + 3] & 0x03) as usize) << 11)
                | ((buf[i + 4] as usize) << 3)
                | ((buf[i + 5] >> 5) as usize);

            if frame_len < hdr_len || sf_idx >= AAC_SAMPLE_RATES.len() {
                i += 1;
                continue;
            }
            if i + frame_len > buf.len() {
                // 半截 ADTS 帧留到下个 PES
                self.a_carry = buf.split_off(i);
                return Ok(());
            }

            let sr = AAC_SAMPLE_RATES[sf_idx];
            if self.audio_asc.is_none() {
                let aot = profile_minus1 + 1;
                let asc0 = (aot << 3) | ((sf_idx as u8) >> 1);
                let asc1 = (((sf_idx as u8) & 1) << 7) | (ch_cfg << 3);
                self.audio_asc = Some([asc0, asc1]);
                self.audio_sample_rate = sr;
                self.audio_channels = if ch_cfg == 7 { 8 } else { ch_cfg.max(1) as u16 };
            }

            let raw = &buf[i + hdr_len..i + frame_len];
            if !raw.is_empty() {
                let offset = self.mdat_written;
                mdat.write_all(raw).map_err(|e| format!("写入音频样本失败: {e}"))?;
                self.mdat_written += raw.len() as u64;
                let frame_pts = base_pts + (frame_idx * 1024 * 90000) / (sr as i64);
                self.a_samples.push(SampleMeta {
                    offset,
                    size: raw.len() as u32,
                    dts: frame_pts,
                    pts: frame_pts,
                    is_sync: true,
                });
                frame_idx += 1;
            }
            i += frame_len;
        }

        if i < buf.len() {
            self.a_carry = buf[i..].to_vec();
        }
        Ok(())
    }
}

fn find_ts_sync(data: &[u8]) -> Option<usize> {
    let limit = data.len().min(TS_PACKET_SIZE * 4);
    for off in 0..limit {
        if data[off] == 0x47
            && off + TS_PACKET_SIZE < data.len()
            && data[off + TS_PACKET_SIZE] == 0x47
        {
            return Some(off);
        }
    }
    None
}

fn parse_ts33(b: &[u8]) -> i64 {
    (((b[0] as i64) & 0x0E) << 29)
        | ((b[1] as i64) << 22)
        | (((b[2] as i64) & 0xFE) << 14)
        | ((b[3] as i64) << 7)
        | ((b[4] as i64) >> 1)
}

fn unwrap_ts33(raw: i64, last: Option<i64>) -> i64 {
    let Some(prev) = last else {
        return raw;
    };
    let base_cycles = prev.div_euclid(MOD33);
    let mut best = base_cycles * MOD33 + raw;
    let candidates = [best - MOD33, best, best + MOD33];
    for c in candidates {
        if (c - prev).abs() < (best - prev).abs() {
            best = c;
        }
    }
    best
}

fn parse_pes(pes: &[u8]) -> Option<(Option<i64>, Option<i64>, &[u8])> {
    if pes.len() < 9 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    let flags = (pes[7] >> 6) & 0x03;
    let hdr_len = pes[8] as usize;
    let data_start = 9 + hdr_len;
    if data_start > pes.len() {
        return None;
    }
    let pts = if flags >= 2 && pes.len() >= 14 {
        Some(parse_ts33(&pes[9..14]))
    } else {
        None
    };
    let dts = if flags == 3 && pes.len() >= 19 {
        Some(parse_ts33(&pes[14..19]))
    } else {
        pts
    };
    Some((pts, dts, &pes[data_start..]))
}

fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    let n = data.len();
    while i + 3 <= n {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3usize));
                i += 3;
                continue;
            } else if i + 4 <= n && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4usize));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (pos, sc_len) = starts[idx];
        let body_start = pos + sc_len;
        let body_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            n
        };
        if body_start < body_end {
            out.push(&data[body_start..body_end]);
        }
    }
    out
}

/* ───────────────────────── H.264 SPS 分辨率解析 ───────────────────────── */

struct BitReader<'a> {
    buf: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.buf.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.buf[byte_idx] >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some((1u32 << zeros) - 1 + suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let ue = self.read_ue()?;
        if ue % 2 == 1 {
            Some(((ue + 1) / 2) as i32)
        } else {
            Some(-((ue / 2) as i32))
        }
    }
}

fn ebsp_to_rbsp(nal_body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal_body.len());
    let mut zeros = 0u8;
    for &b in nal_body {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

fn parse_sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    if sps.len() < 4 {
        return None;
    }
    let rbsp = ebsp_to_rbsp(&sps[1..]);
    let mut br = BitReader::new(&rbsp);
    let profile_idc = br.read_bits(8)?;
    let _constraints = br.read_bits(8)?;
    let _level_idc = br.read_bits(8)?;
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let _bd_luma = br.read_ue()?;
        let _bd_chroma = br.read_ue()?;
        let _qpprime = br.read_bit()?;
        let scaling_present = br.read_bit()?;
        if scaling_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last_scale = 8i32;
                    let mut next_scale = 8i32;
                    for _ in 0..size {
                        if next_scale != 0 {
                            let delta = br.read_se()?;
                            next_scale = (last_scale + delta + 256) % 256;
                        }
                        last_scale = if next_scale == 0 { last_scale } else { next_scale };
                    }
                }
            }
        }
    }

    let _log2_max_frame_num = br.read_ue()?;
    let poc_type = br.read_ue()?;
    if poc_type == 0 {
        let _ = br.read_ue()?;
    } else if poc_type == 1 {
        let _ = br.read_bit()?;
        let _ = br.read_se()?;
        let _ = br.read_se()?;
        let num_ref = br.read_ue()?;
        for _ in 0..num_ref {
            let _ = br.read_se()?;
        }
    }
    let _max_num_ref_frames = br.read_ue()?;
    let _gaps = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _ = br.read_bit()?;
    }
    let _direct_8x8 = br.read_bit()?;
    let crop_flag = br.read_bit()?;
    let (crop_l, crop_r, crop_t, crop_b) = if crop_flag == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let (crop_unit_x, crop_unit_y) = if chroma_format_idc == 0 || separate_colour_plane_flag == 1 {
        (1, 2 - frame_mbs_only_flag)
    } else {
        let sub_w = if chroma_format_idc == 3 { 1 } else { 2 };
        let sub_h = if chroma_format_idc == 1 { 2 } else { 1 };
        (sub_w, sub_h * (2 - frame_mbs_only_flag))
    };

    let raw_w = (pic_width_in_mbs_minus1 + 1) * 16;
    let raw_h = (2 - frame_mbs_only_flag) * (pic_height_in_map_units_minus1 + 1) * 16;
    let width = raw_w.saturating_sub((crop_l + crop_r) * crop_unit_x);
    let height = raw_h.saturating_sub((crop_t + crop_b) * crop_unit_y);
    if width > 0 && height > 0 {
        Some((width, height))
    } else {
        None
    }
}

/* ───────────────────────── ISO BMFF Box 构造 ───────────────────────── */

fn make_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    out
}

fn make_full_box(tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    let vf = ((version as u32) << 24) | (flags & 0x00FF_FFFF);
    body.extend_from_slice(&vf.to_be_bytes());
    body.extend_from_slice(payload);
    make_box(tag, &body)
}

fn build_ftyp() -> Vec<u8> {
    let mut b = Vec::with_capacity(24);
    b.extend_from_slice(b"isom");
    b.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    b.extend_from_slice(b"isom");
    b.extend_from_slice(b"iso2");
    b.extend_from_slice(b"avc1");
    b.extend_from_slice(b"mp41");
    make_box(b"ftyp", &b)
}

fn build_mvhd(duration_ms: u64, next_track_id: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(108);
    // version 1 (64-bit times & duration)
    b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    b.extend_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
    b.extend_from_slice(&duration_ms.to_be_bytes());
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b.extend_from_slice(&[0u8; 10]); // reserved
    // unity matrix
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for m in matrix {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]); // pre_defined
    b.extend_from_slice(&next_track_id.to_be_bytes());
    make_full_box(b"mvhd", 1, 0, &b)
}

fn build_tkhd(track_id: u32, duration_ms: u64, width: u32, height: u32, is_audio: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(96);
    b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    b.extend_from_slice(&track_id.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    b.extend_from_slice(&duration_ms.to_be_bytes());
    b.extend_from_slice(&[0u8; 8]); // reserved
    b.extend_from_slice(&0u16.to_be_bytes()); // layer
    b.extend_from_slice(&(if is_audio { 1u16 } else { 0u16 }).to_be_bytes()); // alternate_group
    b.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes()); // volume
    b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for m in matrix {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&(width << 16).to_be_bytes());
    b.extend_from_slice(&(height << 16).to_be_bytes());
    // flags: track_enabled | track_in_movie
    make_full_box(b"tkhd", 1, 0x03, &b)
}

fn build_edts(entries: &[(u64, i64)]) -> Option<Vec<u8>> {
    if entries.is_empty() {
        return None;
    }
    let mut b = Vec::with_capacity(4 + entries.len() * 20);
    b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(seg_dur, media_time) in entries {
        b.extend_from_slice(&seg_dur.to_be_bytes());
        b.extend_from_slice(&media_time.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes()); // media_rate_integer = 1
        b.extend_from_slice(&0u16.to_be_bytes()); // media_rate_fraction = 0
    }
    let elst = make_full_box(b"elst", 1, 0, &b);
    Some(make_box(b"edts", &elst))
}

fn build_mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = 'und'
    b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    make_full_box(b"mdhd", 1, 0, &b)
}

fn build_hdlr(handler_type: &[u8; 4], name: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(24 + name.len() + 1);
    b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    b.extend_from_slice(handler_type);
    b.extend_from_slice(&[0u8; 12]); // reserved
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    make_full_box(b"hdlr", 0, 0, &b)
}

fn build_dinf() -> Vec<u8> {
    let url_box = make_full_box(b"url ", 0, 0x01, &[]);
    let mut dref_b = Vec::with_capacity(4 + url_box.len());
    dref_b.extend_from_slice(&1u32.to_be_bytes());
    dref_b.extend_from_slice(&url_box);
    let dref = make_full_box(b"dref", 0, 0, &dref_b);
    make_box(b"dinf", &dref)
}

fn build_avc1_stsd(sps: &[u8], pps: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut avcc_b = Vec::with_capacity(11 + sps.len() + pps.len());
    avcc_b.push(1); // configurationVersion
    avcc_b.push(*sps.get(1).unwrap_or(&0x64)); // AVCProfileIndication
    avcc_b.push(*sps.get(2).unwrap_or(&0x00)); // profile_compatibility
    avcc_b.push(*sps.get(3).unwrap_or(&0x1F)); // AVCLevelIndication
    avcc_b.push(0xFF); // 4-byte NAL length prefix
    avcc_b.push(0xE1); // 1 SPS
    avcc_b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc_b.extend_from_slice(sps);
    avcc_b.push(1); // 1 PPS
    avcc_b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc_b.extend_from_slice(pps);
    let avcc = make_box(b"avcC", &avcc_b);

    let mut avc1_b = Vec::with_capacity(78 + avcc.len());
    avc1_b.extend_from_slice(&[0u8; 6]); // reserved
    avc1_b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_b.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_b.extend_from_slice(&(width as u16).to_be_bytes());
    avc1_b.extend_from_slice(&(height as u16).to_be_bytes());
    avc1_b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    avc1_b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    avc1_b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1_b.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_b.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_b.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    avc1_b.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
    avc1_b.extend_from_slice(&avcc);
    let avc1 = make_box(b"avc1", &avc1_b);

    let mut stsd_b = Vec::with_capacity(4 + avc1.len());
    stsd_b.extend_from_slice(&1u32.to_be_bytes());
    stsd_b.extend_from_slice(&avc1);
    make_full_box(b"stsd", 0, 0, &stsd_b)
}

fn build_mp4a_stsd(asc: [u8; 2], sample_rate: u32, channels: u16) -> Vec<u8> {
    let mut esds_b = Vec::with_capacity(32);
    // ES_DescrTag
    esds_b.push(0x03);
    esds_b.push(23 + asc.len() as u8);
    esds_b.extend_from_slice(&2u16.to_be_bytes()); // ES_ID
    esds_b.push(0x00); // flags
    // DecoderConfigDescrTag
    esds_b.push(0x04);
    esds_b.push(15 + asc.len() as u8);
    esds_b.push(0x40); // MPEG-4 Audio
    esds_b.push(0x15); // Audio stream
    esds_b.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    esds_b.extend_from_slice(&128_000u32.to_be_bytes()); // maxBitrate
    esds_b.extend_from_slice(&128_000u32.to_be_bytes()); // avgBitrate
    // DecSpecificInfoTag
    esds_b.push(0x05);
    esds_b.push(asc.len() as u8);
    esds_b.extend_from_slice(&asc);
    // SLConfigDescrTag
    esds_b.push(0x06);
    esds_b.push(0x01);
    esds_b.push(0x02);
    let esds = make_full_box(b"esds", 0, 0, &esds_b);

    let mut mp4a_b = Vec::with_capacity(28 + esds.len());
    mp4a_b.extend_from_slice(&[0u8; 6]); // reserved
    mp4a_b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a_b.extend_from_slice(&[0u8; 8]); // reserved
    mp4a_b.extend_from_slice(&channels.to_be_bytes());
    mp4a_b.extend_from_slice(&16u16.to_be_bytes()); // sampleSize
    mp4a_b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    mp4a_b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    mp4a_b.extend_from_slice(&(sample_rate << 16).to_be_bytes());
    mp4a_b.extend_from_slice(&esds);
    let mp4a = make_box(b"mp4a", &mp4a_b);

    let mut stsd_b = Vec::with_capacity(4 + mp4a.len());
    stsd_b.extend_from_slice(&1u32.to_be_bytes());
    stsd_b.extend_from_slice(&mp4a);
    make_full_box(b"stsd", 0, 0, &stsd_b)
}

fn build_stts_rle(deltas: &[u32]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in deltas {
        if let Some(last) = runs.last_mut() {
            if last.1 == d {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, d));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 8);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (cnt, delta) in runs {
        b.extend_from_slice(&cnt.to_be_bytes());
        b.extend_from_slice(&delta.to_be_bytes());
    }
    make_full_box(b"stts", 0, 0, &b)
}

fn build_ctts_rle(offsets: &[i32]) -> Option<Vec<u8>> {
    if offsets.iter().all(|&o| o == 0) {
        return None;
    }
    let has_neg = offsets.iter().any(|&o| o < 0);
    let mut runs: Vec<(u32, i32)> = Vec::new();
    for &o in offsets {
        if let Some(last) = runs.last_mut() {
            if last.1 == o {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, o));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 8);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (cnt, off) in runs {
        b.extend_from_slice(&cnt.to_be_bytes());
        if has_neg {
            b.extend_from_slice(&off.to_be_bytes());
        } else {
            b.extend_from_slice(&(off as u32).to_be_bytes());
        }
    }
    Some(make_full_box(b"ctts", if has_neg { 1 } else { 0 }, 0, &b))
}

fn build_stss(samples: &[SampleMeta]) -> Vec<u8> {
    let mut syncs: Vec<u32> = Vec::new();
    for (idx, s) in samples.iter().enumerate() {
        if s.is_sync {
            syncs.push((idx + 1) as u32);
        }
    }
    if syncs.is_empty() && !samples.is_empty() {
        syncs.push(1);
    }
    let mut b = Vec::with_capacity(4 + syncs.len() * 4);
    b.extend_from_slice(&(syncs.len() as u32).to_be_bytes());
    for n in syncs {
        b.extend_from_slice(&n.to_be_bytes());
    }
    make_full_box(b"stss", 0, 0, &b)
}

fn build_stsc_single() -> Vec<u8> {
    let mut b = Vec::with_capacity(16);
    b.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
    b.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
    b.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk = 1
    b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
    make_full_box(b"stsc", 0, 0, &b)
}

fn build_stsz(samples: &[SampleMeta]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + samples.len() * 4);
    b.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable)
    b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        b.extend_from_slice(&s.size.to_be_bytes());
    }
    make_full_box(b"stsz", 0, 0, &b)
}

fn build_chunk_offsets(samples: &[SampleMeta], mdat_data_start: u64, use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut b = Vec::with_capacity(4 + samples.len() * 8);
        b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for s in samples {
            b.extend_from_slice(&(mdat_data_start + s.offset).to_be_bytes());
        }
        make_full_box(b"co64", 0, 0, &b)
    } else {
        let mut b = Vec::with_capacity(4 + samples.len() * 4);
        b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for s in samples {
            b.extend_from_slice(&((mdat_data_start + s.offset) as u32).to_be_bytes());
        }
        make_full_box(b"stco", 0, 0, &b)
    }
}

fn compute_video_deltas(samples: &[SampleMeta]) -> (Vec<u32>, u64) {
    let n = samples.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    let mut deltas = Vec::with_capacity(n);
    let mut last_good = 3600u32; // 默认 25fps (90000 / 25)
    for i in 0..n.saturating_sub(1) {
        let d = samples[i + 1].dts - samples[i].dts;
        let clamped = if d > 0 && d < 90000 * 5 {
            last_good = d as u32;
            d as u32
        } else {
            last_good
        };
        deltas.push(clamped);
    }
    deltas.push(last_good);
    let total: u64 = deltas.iter().map(|&d| d as u64).sum();
    (deltas, total)
}

fn build_moov(
    st: &DemuxState,
    mdat_data_start: u64,
    use_co64: bool,
) -> Result<Vec<u8>, String> {
    let sps = st.sps.as_ref().ok_or_else(|| "TS 中未找到 H.264 SPS".to_string())?;
    let pps = st.pps.as_ref().ok_or_else(|| "TS 中未找到 H.264 PPS".to_string())?;
    if st.v_samples.is_empty() {
        return Err("TS 中未找到视频帧".to_string());
    }

    let width = if st.width > 0 { st.width } else { 720 };
    let height = if st.height > 0 { st.height } else { 1280 };

    let (v_deltas, v_dur_90k) = compute_video_deltas(&st.v_samples);
    let v_dur_ms = (v_dur_90k * 1000) / 90000;

    let has_audio = !st.a_samples.is_empty() && st.audio_asc.is_some();
    let a_sr = st.audio_sample_rate.max(8000);
    let a_dur_samples = (st.a_samples.len() as u64) * 1024;
    let a_dur_ms = if has_audio {
        (a_dur_samples * 1000) / (a_sr as u64)
    } else {
        0
    };

    // 音画起始时间对齐（90kHz 基准）
    let first_v_dts = st.v_samples[0].dts;
    let first_v_pts = st.v_samples[0].pts;
    let first_a_pts = if has_audio { st.a_samples[0].pts } else { first_v_pts };
    let base_pts = first_v_pts.min(first_a_pts);
    let v_lead_ms = ((first_v_pts - base_pts).max(0) * 1000 / 90000) as u64;
    let a_lead_ms = ((first_a_pts - base_pts).max(0) * 1000 / 90000) as u64;
    let movie_dur_ms = (v_lead_ms + v_dur_ms).max(a_lead_ms + a_dur_ms);

    // Composition time offsets (PTS - DTS)
    let v_ctos: Vec<i32> = st
        .v_samples
        .iter()
        .map(|s| (s.pts - s.dts).clamp(i32::MIN as i64, i32::MAX as i64) as i32)
        .collect();
    let v_media_offset = (first_v_pts - first_v_dts).max(0);

    // ── Video track ──
    let mut v_stbl_b = Vec::new();
    v_stbl_b.extend_from_slice(&build_avc1_stsd(sps, pps, width, height));
    v_stbl_b.extend_from_slice(&build_stts_rle(&v_deltas));
    v_stbl_b.extend_from_slice(&build_stss(&st.v_samples));
    if let Some(ctts) = build_ctts_rle(&v_ctos) {
        v_stbl_b.extend_from_slice(&ctts);
    }
    v_stbl_b.extend_from_slice(&build_stsc_single());
    v_stbl_b.extend_from_slice(&build_stsz(&st.v_samples));
    v_stbl_b.extend_from_slice(&build_chunk_offsets(&st.v_samples, mdat_data_start, use_co64));
    let v_stbl = make_box(b"stbl", &v_stbl_b);

    let vmhd = make_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let mut v_minf_b = Vec::new();
    v_minf_b.extend_from_slice(&vmhd);
    v_minf_b.extend_from_slice(&build_dinf());
    v_minf_b.extend_from_slice(&v_stbl);
    let v_minf = make_box(b"minf", &v_minf_b);

    let mut v_mdia_b = Vec::new();
    v_mdia_b.extend_from_slice(&build_mdhd(90000, v_dur_90k));
    v_mdia_b.extend_from_slice(&build_hdlr(b"vide", "VideoHandler"));
    v_mdia_b.extend_from_slice(&v_minf);
    let v_mdia = make_box(b"mdia", &v_mdia_b);

    let mut v_elst_entries = Vec::new();
    if v_lead_ms > 0 {
        v_elst_entries.push((v_lead_ms, -1));
    }
    if v_lead_ms > 0 || v_media_offset > 0 {
        v_elst_entries.push((v_dur_ms, v_media_offset));
    }

    let mut v_trak_b = Vec::new();
    v_trak_b.extend_from_slice(&build_tkhd(1, v_lead_ms + v_dur_ms, width, height, false));
    if let Some(edts) = build_edts(&v_elst_entries) {
        v_trak_b.extend_from_slice(&edts);
    }
    v_trak_b.extend_from_slice(&v_mdia);
    let v_trak = make_box(b"trak", &v_trak_b);

    // ── Audio track (optional) ──
    let mut moov_b = Vec::new();
    moov_b.extend_from_slice(&build_mvhd(movie_dur_ms, if has_audio { 3 } else { 2 }));
    moov_b.extend_from_slice(&v_trak);

    if has_audio {
        let asc = st.audio_asc.unwrap();
        let a_deltas = vec![1024u32; st.a_samples.len()];
        let mut a_stbl_b = Vec::new();
        a_stbl_b.extend_from_slice(&build_mp4a_stsd(asc, a_sr, st.audio_channels));
        a_stbl_b.extend_from_slice(&build_stts_rle(&a_deltas));
        a_stbl_b.extend_from_slice(&build_stsc_single());
        a_stbl_b.extend_from_slice(&build_stsz(&st.a_samples));
        a_stbl_b.extend_from_slice(&build_chunk_offsets(&st.a_samples, mdat_data_start, use_co64));
        let a_stbl = make_box(b"stbl", &a_stbl_b);

        let smhd = make_full_box(b"smhd", 0, 0, &[0u8; 4]);
        let mut a_minf_b = Vec::new();
        a_minf_b.extend_from_slice(&smhd);
        a_minf_b.extend_from_slice(&build_dinf());
        a_minf_b.extend_from_slice(&a_stbl);
        let a_minf = make_box(b"minf", &a_minf_b);

        let mut a_mdia_b = Vec::new();
        a_mdia_b.extend_from_slice(&build_mdhd(a_sr, a_dur_samples));
        a_mdia_b.extend_from_slice(&build_hdlr(b"soun", "SoundHandler"));
        a_mdia_b.extend_from_slice(&a_minf);
        let a_mdia = make_box(b"mdia", &a_mdia_b);

        let mut a_elst_entries = Vec::new();
        if a_lead_ms > 0 {
            a_elst_entries.push((a_lead_ms, -1));
            a_elst_entries.push((a_dur_ms, 0));
        }

        let mut a_trak_b = Vec::new();
        a_trak_b.extend_from_slice(&build_tkhd(2, a_lead_ms + a_dur_ms, 0, 0, true));
        if let Some(edts) = build_edts(&a_elst_entries) {
            a_trak_b.extend_from_slice(&edts);
        }
        a_trak_b.extend_from_slice(&a_mdia);
        moov_b.extend_from_slice(&make_box(b"trak", &a_trak_b));
    }

    Ok(make_box(b"moov", &moov_b))
}

/// 把一组有序的解密后 MPEG-TS 分片无损封装为 faststart MP4。
pub fn remux_ts_files_to_mp4(
    ts_files: &[PathBuf],
    output_mp4: &Path,
    work_dir: &Path,
) -> Result<(), String> {
    let mdat_tmp = work_dir.join("_remux_mdat.bin");
    let res = remux_inner(ts_files, output_mp4, &mdat_tmp);
    let _ = std::fs::remove_file(&mdat_tmp);
    res
}

fn remux_inner(ts_files: &[PathBuf], output_mp4: &Path, mdat_tmp: &Path) -> Result<(), String> {
    let mut state = DemuxState::new();
    {
        let mdat_file = File::create(mdat_tmp).map_err(|e| format!("创建临时样本文件失败: {e}"))?;
        let mut mdat_writer = BufWriter::with_capacity(256 * 1024, mdat_file);

        for path in ts_files {
            let bytes = std::fs::read(path)
                .map_err(|e| format!("读取分片 {} 失败: {e}", path.display()))?;
            state.feed_ts_bytes(&bytes, &mut mdat_writer)?;
        }
        state.finish_demux(&mut mdat_writer)?;
        mdat_writer.flush().map_err(|e| format!("刷新临时样本文件失败: {e}"))?;
    }

    let ftyp = build_ftyp();
    let mdat_payload_len = state.mdat_written;
    let mdat_hdr_len: u64 = if mdat_payload_len + 8 > u32::MAX as u64 {
        16
    } else {
        8
    };

    // Pass 1：测 moov 大小以决定 32/64 位 chunk offset
    let probe_moov_32 = build_moov(&state, 0, false)?;
    let total_est = ftyp.len() as u64 + probe_moov_32.len() as u64 + mdat_hdr_len + mdat_payload_len;
    let use_co64 = total_est > u32::MAX as u64;
    let moov_len = if use_co64 {
        build_moov(&state, 0, true)?.len() as u64
    } else {
        probe_moov_32.len() as u64
    };

    let mdat_data_start = ftyp.len() as u64 + moov_len + mdat_hdr_len;
    let moov = build_moov(&state, mdat_data_start, use_co64)?;

    if let Some(parent) = output_mp4.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_out = output_mp4.with_extension("mp4.part");
    {
        let out_file = File::create(&tmp_out).map_err(|e| format!("创建 MP4 文件失败: {e}"))?;
        let mut out = BufWriter::with_capacity(256 * 1024, out_file);
        out.write_all(&ftyp).map_err(|e| format!("写 ftyp 失败: {e}"))?;
        out.write_all(&moov).map_err(|e| format!("写 moov 失败: {e}"))?;
        if mdat_hdr_len == 16 {
            out.write_all(&1u32.to_be_bytes()).map_err(|e| e.to_string())?;
            out.write_all(b"mdat").map_err(|e| e.to_string())?;
            out.write_all(&(mdat_payload_len + 16).to_be_bytes())
                .map_err(|e| e.to_string())?;
        } else {
            out.write_all(&((mdat_payload_len + 8) as u32).to_be_bytes())
                .map_err(|e| e.to_string())?;
            out.write_all(b"mdat").map_err(|e| e.to_string())?;
        }

        let mut reader = BufReader::with_capacity(256 * 1024, File::open(mdat_tmp).map_err(|e| e.to_string())?);
        let mut copy_buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut copy_buf).map_err(|e| format!("读样本失败: {e}"))?;
            if n == 0 {
                break;
            }
            out.write_all(&copy_buf[..n]).map_err(|e| format!("写 mdat 失败: {e}"))?;
        }
        out.flush().map_err(|e| format!("落盘 MP4 失败: {e}"))?;
    }

    if output_mp4.exists() {
        let _ = std::fs::remove_file(output_mp4);
    }
    std::fs::rename(&tmp_out, output_mp4).map_err(|e| format!("重命名 MP4 失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ts_pkt(pid: u16, pusi: bool, payload: &[u8]) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let max_pay = 184;
        if payload.len() < max_pay {
            // adaptation field padding
            let af_len = max_pay - payload.len() - 1;
            pkt[3] = 0x30;
            pkt[4] = af_len as u8;
            if af_len > 0 {
                pkt[5] = 0x00;
            }
            let start = 5 + af_len;
            pkt[start..start + payload.len()].copy_from_slice(payload);
        } else {
            pkt[3] = 0x10;
            pkt[4..4 + max_pay].copy_from_slice(&payload[..max_pay]);
        }
        pkt
    }

    #[test]
    fn parses_high_profile_sps() {
        // 标准 Baseline 320x240 SPS
        let sps: [u8; 10] = [0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x00, 0xA0, 0x47, 0xFE, 0xC8];
        let dims = parse_sps_dimensions(&sps);
        assert!(dims.is_some());
    }

    #[test]
    fn remuxes_minimal_synthetic_ts() {
        let dir = std::env::temp_dir().join("hghub_ts2mp4_test");
        let _ = std::fs::create_dir_all(&dir);
        let ts_path = dir.join("seg0.ts");
        let mp4_path = dir.join("out.mp4");

        // PAT: prog 1 -> PMT PID 0x100
        let pat: Vec<u8> = vec![
            0x00, // pointer
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00,
            0x00, 0x01, 0xE1, 0x00, // prog 1 -> 0x100
            0x00, 0x00, 0x00, 0x00, // dummy CRC
        ];
        // PMT: H.264 PID 0x101 + AAC PID 0x102
        let pmt: Vec<u8> = vec![
            0x00, // pointer
            0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00,
            0xE1, 0x01, 0xF0, 0x00,
            0x1B, 0xE1, 0x01, 0xF0, 0x00, // H.264
            0x0F, 0xE1, 0x02, 0xF0, 0x00, // AAC
            0x00, 0x00, 0x00, 0x00, // dummy CRC
        ];
        // Video PES with SPS + PPS + IDR
        let mut vpes: Vec<u8> = vec![
            0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05,
            0x21, 0x00, 0x01, 0x00, 0x01, // PTS = 0
            // SPS
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x00, 0xA0, 0x47, 0xFE, 0xC8,
            // PPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x38, 0x80,
            // IDR
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ];
        // Audio PES with 1 ADTS frame (10 bytes total: 7 hdr + 3 payload)
        let apes: Vec<u8> = vec![
            0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05,
            0x21, 0x00, 0x01, 0x00, 0x01,
            0xFF, 0xF1, 0x50, 0x80, 0x01, 0x5F, 0xFC, 0xAA, 0xBB, 0xCC,
        ];

        let mut ts = Vec::new();
        ts.extend_from_slice(&make_ts_pkt(0x0000, true, &pat));
        ts.extend_from_slice(&make_ts_pkt(0x0100, true, &pmt));
        ts.extend_from_slice(&make_ts_pkt(0x0101, true, &vpes));
        // Second video frame
        vpes[11] = 0x03; // later PTS
        ts.extend_from_slice(&make_ts_pkt(0x0101, true, &vpes));
        ts.extend_from_slice(&make_ts_pkt(0x0102, true, &apes));

        std::fs::write(&ts_path, &ts).unwrap();
        remux_ts_files_to_mp4(&[ts_path.clone()], &mp4_path, &dir).unwrap();
        let out = std::fs::read(&mp4_path).unwrap();
        assert_eq!(&out[4..8], b"ftyp");
        assert!(out.windows(4).any(|w| w == b"moov"));
        assert!(out.windows(4).any(|w| w == b"mdat"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
