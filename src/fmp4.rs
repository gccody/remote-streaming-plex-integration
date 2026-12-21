//! Fragmented MP4 (HLS fMP4) -> fast-start MP4 index.
//!
//! A fragmented MP4 has no sample index: a player that wants to seek, or to
//! know the duration, has to walk every `moof` in the file. Over HTTP that's
//! one round trip per fragment (a 4K film is ~1,500), which is why browsers
//! sat for minutes before playing. HLS players avoid it with the playlist.
//!
//! Here the `moof`s are read once at probe time and turned into a regular
//! `moov` with full sample tables (`stts`/`ctts`/`stss`/`stsz`/`stsc`/`co64`).
//! The virtual file becomes
//!
//! ```text
//! [ftyp][moov][mdat header] [segment 1][segment 2]...
//! ```
//!
//! where the segments are served unchanged: their `moof`/`mdat` boxes are
//! just bytes inside the big `mdat`, and the chunk offsets point at the
//! sample data inside them. Nothing is re-encoded or copied.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};

/// One box: its type, and the byte ranges of the whole box and its payload
/// within the buffer it was found in.
#[derive(Debug, Clone, Copy)]
struct BoxRef {
    typ: [u8; 4],
    start: usize,
    body: usize,
    end: usize,
}

/// The boxes directly inside `buf[from..to]`.
fn children(buf: &[u8], from: usize, to: usize) -> Result<Vec<BoxRef>> {
    let mut out = Vec::new();
    let mut pos = from;
    while pos + 8 <= to {
        let size32 = u32::from_be_bytes(buf[pos..pos + 4].try_into()?) as u64;
        let typ: [u8; 4] = buf[pos + 4..pos + 8].try_into()?;
        let (size, hdr) = match size32 {
            0 => ((to - pos) as u64, 8),
            1 => {
                if pos + 16 > to {
                    bail!("truncated box header");
                }
                (u64::from_be_bytes(buf[pos + 8..pos + 16].try_into()?), 16)
            }
            n => (n, 8),
        };
        let end = pos as u64 + size;
        if size < hdr as u64 || end > to as u64 {
            bail!("box {} overruns its parent", String::from_utf8_lossy(&typ));
        }
        out.push(BoxRef {
            typ,
            start: pos,
            body: pos + hdr,
            end: end as usize,
        });
        pos = end as usize;
    }
    Ok(out)
}

fn find<'a>(boxes: &'a [BoxRef], typ: &[u8; 4]) -> Option<&'a BoxRef> {
    boxes.iter().find(|b| &b.typ == typ)
}

/// Reads big-endian fields from a box payload.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .buf
            .get(self.pos..self.pos + n)
            .ok_or_else(|| anyhow!("box payload too short"))?;
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }
    fn u24(&mut self) -> Result<u32> {
        let b = self.take(3)?;
        Ok(u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into()?))
    }
    fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }
}

/// Default sample values from `trex`.
#[derive(Debug, Default, Clone, Copy)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Debug, Clone)]
struct InitTrack {
    id: u32,
    tkhd: Vec<u8>,
    timescale: u32,
    language: u16,
    hdlr: Vec<u8>,
    /// `minf` children other than `stbl` (`vmhd`/`smhd`, `dinf`...).
    minf_rest: Vec<Vec<u8>>,
    stsd: Vec<u8>,
    trex: Defaults,
    /// Leading empty edits (movie timescale) and the first media edit's
    /// media time, from the init's edit list.
    empty_edit: u64,
    media_time: i64,
}

/// What the init segment says about the movie.
#[derive(Debug, Clone)]
pub struct Init {
    ftyp: Vec<u8>,
    timescale: u32,
    tracks: Vec<InitTrack>,
}

/// Parse an fMP4 init segment (`ftyp` + `moov` with `mvex`).
pub fn parse_init(buf: &[u8]) -> Result<Init> {
    let top = children(buf, 0, buf.len())?;
    let ftyp = find(&top, b"ftyp")
        .map(|b| buf[b.start..b.end].to_vec())
        .unwrap_or_else(|| {
            make_box(
                b"ftyp",
                &[b"isom".as_slice(), &0u32.to_be_bytes(), b"isomiso2avc1mp41"].concat(),
            )
        });
    let moov = find(&top, b"moov").ok_or_else(|| anyhow!("init segment has no moov"))?;
    let kids = children(buf, moov.body, moov.end)?;
    let mvhd = find(&kids, b"mvhd").ok_or_else(|| anyhow!("no mvhd"))?;
    let timescale = {
        let mut c = Cursor::new(&buf[mvhd.body..mvhd.end]);
        let v = c.u8()?;
        c.skip(3)?;
        c.skip(if v == 1 { 16 } else { 8 })?;
        c.u32()?
    };
    let mut trex = HashMap::new();
    if let Some(mvex) = find(&kids, b"mvex") {
        for b in children(buf, mvex.body, mvex.end)? {
            if &b.typ == b"trex" {
                let mut c = Cursor::new(&buf[b.body..b.end]);
                c.skip(4)?;
                let id = c.u32()?;
                c.skip(4)?;
                trex.insert(
                    id,
                    Defaults {
                        duration: c.u32()?,
                        size: c.u32()?,
                        flags: c.u32()?,
                    },
                );
            }
        }
    }
    let mut tracks = Vec::new();
    for trak in kids.iter().filter(|b| &b.typ == b"trak") {
        let t = children(buf, trak.body, trak.end)?;
        let tkhd = find(&t, b"tkhd").ok_or_else(|| anyhow!("no tkhd"))?;
        let id = {
            let mut c = Cursor::new(&buf[tkhd.body..tkhd.end]);
            let v = c.u8()?;
            c.skip(3)?;
            c.skip(if v == 1 { 16 } else { 8 })?;
            c.u32()?
        };
        let (empty_edit, media_time) = match find(&t, b"edts") {
            Some(edts) => read_elst(buf, edts)?,
            None => (0, 0),
        };
        let mdia = find(&t, b"mdia").ok_or_else(|| anyhow!("no mdia"))?;
        let m = children(buf, mdia.body, mdia.end)?;
        let mdhd = find(&m, b"mdhd").ok_or_else(|| anyhow!("no mdhd"))?;
        let (ts, language) = {
            let mut c = Cursor::new(&buf[mdhd.body..mdhd.end]);
            let v = c.u8()?;
            c.skip(3)?;
            c.skip(if v == 1 { 16 } else { 8 })?;
            let ts = c.u32()?;
            c.skip(if v == 1 { 8 } else { 4 })?;
            (ts, c.u16()?)
        };
        let hdlr = find(&m, b"hdlr").ok_or_else(|| anyhow!("no hdlr"))?;
        let minf = find(&m, b"minf").ok_or_else(|| anyhow!("no minf"))?;
        let mi = children(buf, minf.body, minf.end)?;
        let stbl = find(&mi, b"stbl").ok_or_else(|| anyhow!("no stbl"))?;
        let st = children(buf, stbl.body, stbl.end)?;
        let stsd = find(&st, b"stsd").ok_or_else(|| anyhow!("no stsd"))?;
        if ts == 0 {
            bail!("track {id} has timescale 0");
        }
        tracks.push(InitTrack {
            id,
            tkhd: buf[tkhd.start..tkhd.end].to_vec(),
            timescale: ts,
            language,
            hdlr: buf[hdlr.start..hdlr.end].to_vec(),
            minf_rest: mi
                .iter()
                .filter(|b| &b.typ != b"stbl")
                .map(|b| buf[b.start..b.end].to_vec())
                .collect(),
            stsd: buf[stsd.start..stsd.end].to_vec(),
            trex: trex.get(&id).copied().unwrap_or_default(),
            empty_edit,
            media_time,
        });
    }
    if tracks.is_empty() {
        bail!("init segment has no tracks");
    }
    Ok(Init {
        ftyp,
        timescale: if timescale == 0 { 1000 } else { timescale },
        tracks,
    })
}

/// Leading empty edits (summed) and the first media edit's start.
fn read_elst(buf: &[u8], edts: &BoxRef) -> Result<(u64, i64)> {
    let kids = children(buf, edts.body, edts.end)?;
    let Some(elst) = find(&kids, b"elst") else {
        return Ok((0, 0));
    };
    let mut c = Cursor::new(&buf[elst.body..elst.end]);
    let v = c.u8()?;
    c.skip(3)?;
    let n = c.u32()?;
    let mut empty = 0;
    for _ in 0..n {
        let (dur, mt) = if v == 1 {
            (c.u64()?, c.u64()? as i64)
        } else {
            (c.u32()? as u64, c.u32()? as i32 as i64)
        };
        c.skip(4)?;
        if mt < 0 {
            empty += dur;
        } else {
            return Ok((empty, mt));
        }
    }
    Ok((empty, 0))
}

/// Sample tables of one track, collected from its fragments.
#[derive(Debug, Default)]
struct Track {
    durations: Vec<u32>,
    sizes: Vec<u32>,
    sync: Vec<bool>,
    cto: Vec<i32>,
    /// (offset from the start of the mdat payload, samples).
    chunks: Vec<(u64, u32)>,
    first_dts: Option<u64>,
}

/// Collects fragments, then writes the index.
#[derive(Debug)]
pub struct Indexer {
    init: Init,
    tracks: HashMap<u32, Track>,
}

const NON_SYNC: u32 = 0x0001_0000;

impl Indexer {
    pub fn new(init: Init) -> Self {
        Self {
            tracks: init
                .tracks
                .iter()
                .map(|t| (t.id, Track::default()))
                .collect(),
            init,
        }
    }

    /// Add one `moof` box (`moof` holds the whole box). `moof_at` is where
    /// the box starts and `seg_at` where its segment starts, both as offsets
    /// into the mdat payload; `seg_skip` is how many bytes of the segment's
    /// URL come before the segment (an image prefix), for `base_data_offset`.
    pub fn add_moof(
        &mut self,
        moof: &[u8],
        moof_at: u64,
        seg_at: u64,
        seg_skip: u64,
    ) -> Result<()> {
        let top = children(moof, 0, moof.len())?;
        let m = match top.as_slice() {
            [b] if &b.typ == b"moof" => *b,
            _ => bail!("not a moof box"),
        };
        let mut prev_end = moof_at;
        let mut first_traf = true;
        for traf in children(moof, m.body, m.end)?
            .iter()
            .filter(|b| &b.typ == b"traf")
        {
            let parts = children(moof, traf.body, traf.end)?;
            let tfhd = find(&parts, b"tfhd").ok_or_else(|| anyhow!("traf without tfhd"))?;
            let mut c = Cursor::new(&moof[tfhd.body..tfhd.end]);
            c.skip(1)?;
            let flags = c.u24()?;
            let id = c.u32()?;
            let base_offset = if flags & 0x1 != 0 {
                Some(c.u64()?)
            } else {
                None
            };
            if flags & 0x2 != 0 {
                c.skip(4)?;
            }
            let Some(it) = self.init.tracks.iter().find(|t| t.id == id) else {
                continue;
            };
            let d = it.trex;
            let def_dur = if flags & 0x8 != 0 {
                c.u32()?
            } else {
                d.duration
            };
            let def_size = if flags & 0x10 != 0 { c.u32()? } else { d.size };
            let def_flags = if flags & 0x20 != 0 { c.u32()? } else { d.flags };
            let base = match base_offset {
                Some(b) => (seg_at + b)
                    .checked_sub(seg_skip)
                    .ok_or_else(|| anyhow!("base_data_offset before the segment"))?,
                None if flags & 0x2_0000 != 0 || first_traf => moof_at,
                None => prev_end,
            };
            first_traf = false;
            let track = self.tracks.get_mut(&id).expect("tracks mirror init");
            if track.first_dts.is_none() {
                track.first_dts = Some(match find(&parts, b"tfdt") {
                    Some(t) => {
                        let mut c = Cursor::new(&moof[t.body..t.end]);
                        let v = c.u8()?;
                        c.skip(3)?;
                        if v == 1 { c.u64()? } else { c.u32()? as u64 }
                    }
                    None => 0,
                });
            }
            let mut data = base;
            for trun in parts.iter().filter(|b| &b.typ == b"trun") {
                let mut c = Cursor::new(&moof[trun.body..trun.end]);
                let version = c.u8()?;
                let tflags = c.u24()?;
                let count = c.u32()?;
                if tflags & 0x1 != 0 {
                    let off = c.u32()? as i32 as i64;
                    data = (base as i64 + off)
                        .try_into()
                        .map_err(|_| anyhow!("negative data offset"))?;
                }
                let first_flags = if tflags & 0x4 != 0 {
                    Some(c.u32()?)
                } else {
                    None
                };
                let start = data;
                for i in 0..count {
                    let dur = if tflags & 0x100 != 0 {
                        c.u32()?
                    } else {
                        def_dur
                    };
                    let size = if tflags & 0x200 != 0 {
                        c.u32()?
                    } else {
                        def_size
                    };
                    let sflags = if tflags & 0x400 != 0 {
                        c.u32()?
                    } else if i == 0
                        && let Some(f) = first_flags
                    {
                        f
                    } else {
                        def_flags
                    };
                    let cto = if tflags & 0x800 != 0 {
                        let v = c.u32()?;
                        if version == 0 {
                            v.min(i32::MAX as u32) as i32
                        } else {
                            v as i32
                        }
                    } else {
                        0
                    };
                    track.durations.push(dur);
                    track.sizes.push(size);
                    track.sync.push(sflags & NON_SYNC == 0);
                    track.cto.push(cto);
                    data += size as u64;
                }
                if count > 0 {
                    track.chunks.push((start, count));
                }
            }
            prev_end = data;
        }
        Ok(())
    }

    pub fn samples(&self) -> usize {
        self.tracks.values().map(|t| t.sizes.len()).sum()
    }

    /// `[ftyp][moov][mdat header]` for a payload of `payload_len` bytes that
    /// follows it.
    pub fn header(&self, payload_len: u64) -> Result<Vec<u8>> {
        // Chunk offsets are absolute, so they depend on the header's own
        // length; co64 entries have a fixed width, so measure, then write.
        let probe = self.write(0, payload_len)?;
        let out = self.write(probe.len() as u64, payload_len)?;
        if out.len() != probe.len() {
            bail!("index length changed between passes");
        }
        Ok(out)
    }

    fn write(&self, base: u64, payload_len: u64) -> Result<Vec<u8>> {
        let mts = self.init.timescale as u64;
        let mut traks = Vec::new();
        let mut movie_dur = 0u64;
        let mut max_id = 0;
        for t in &self.init.tracks {
            let tr = &self.tracks[&t.id];
            if tr.sizes.is_empty() {
                continue;
            }
            max_id = max_id.max(t.id);
            let ts = t.timescale as u64;
            let media_dur: u64 = tr.durations.iter().map(|&d| d as u64).sum();
            // The flattened media timeline starts at the first fragment's
            // decode time, so the init's edit (media time `m` shown after
            // `empty_edit`) is kept, just rebased. If the edit pointed before
            // the first sample, the gap becomes more empty edit instead.
            let first = tr.first_dts.unwrap_or(0) as i64;
            let mut skip = t.media_time - first;
            let mut gap = 0u64;
            if skip < 0 {
                gap = (-skip) as u64;
                skip = 0;
            }
            // Shown length runs to the last presentation end (decode time +
            // composition offset + duration), not the last decode time.
            let mut dts = 0i64;
            let mut end = 0i64;
            for (&d, &c) in tr.durations.iter().zip(&tr.cto) {
                end = end.max(dts + c as i64 + d as i64);
                dts += d as i64;
            }
            let shown = (end - skip).max(0) as u64;
            let delay = t.empty_edit + (gap * mts).div_ceil(ts);
            let shown_movie = (shown * mts).div_ceil(ts);
            movie_dur = movie_dur.max(delay + shown_movie);

            let mut elst = Vec::new();
            let mut entries = 0u32;
            if delay > 0 {
                elst.extend(delay.to_be_bytes());
                elst.extend((-1i64).to_be_bytes());
                elst.extend(0x0001_0000u32.to_be_bytes());
                entries += 1;
            }
            elst.extend(shown_movie.to_be_bytes());
            elst.extend(skip.to_be_bytes());
            elst.extend(0x0001_0000u32.to_be_bytes());
            entries += 1;
            let elst = full_box(b"elst", 1, 0, &[&entries.to_be_bytes()[..], &elst].concat());
            let edts = make_box(b"edts", &elst);

            let mut mdhd = Vec::new();
            mdhd.extend(0u64.to_be_bytes());
            mdhd.extend(0u64.to_be_bytes());
            mdhd.extend(t.timescale.to_be_bytes());
            mdhd.extend(media_dur.to_be_bytes());
            mdhd.extend(t.language.to_be_bytes());
            mdhd.extend(0u16.to_be_bytes());
            let mdhd = full_box(b"mdhd", 1, 0, &mdhd);

            let stbl = make_box(b"stbl", &self.stbl(t, tr, base)?);
            let mut minf = Vec::new();
            for b in &t.minf_rest {
                minf.extend(b);
            }
            minf.extend(stbl);
            let minf = make_box(b"minf", &minf);
            let mdia = make_box(b"mdia", &[mdhd, t.hdlr.clone(), minf].concat());
            let tkhd = patch_tkhd(&t.tkhd, delay + shown_movie)?;
            traks.push(make_box(b"trak", &[tkhd, edts, mdia].concat()));
        }
        if traks.is_empty() {
            bail!("no samples found in the fragments");
        }

        let mut mvhd = Vec::new();
        mvhd.extend(0u64.to_be_bytes());
        mvhd.extend(0u64.to_be_bytes());
        mvhd.extend((mts as u32).to_be_bytes());
        mvhd.extend(movie_dur.to_be_bytes());
        mvhd.extend(0x0001_0000u32.to_be_bytes()); // rate 1.0
        mvhd.extend(0x0100u16.to_be_bytes()); // volume 1.0
        mvhd.extend([0u8; 10]);
        for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            mvhd.extend(m.to_be_bytes());
        }
        mvhd.extend([0u8; 24]);
        mvhd.extend((max_id + 1).to_be_bytes());
        let mvhd = full_box(b"mvhd", 1, 0, &mvhd);

        let mut moov = mvhd;
        for t in traks {
            moov.extend(t);
        }
        let moov = make_box(b"moov", &moov);
        let mut out = self.init.ftyp.clone();
        out.extend(moov);
        out.extend(1u32.to_be_bytes());
        out.extend(b"mdat");
        out.extend((16 + payload_len).to_be_bytes());
        Ok(out)
    }

    fn stbl(&self, t: &InitTrack, tr: &Track, base: u64) -> Result<Vec<u8>> {
        let mut out = t.stsd.clone();

        // stts: run-length decode deltas.
        let runs = rle(&tr.durations);
        let mut b = (runs.len() as u32).to_be_bytes().to_vec();
        for (n, d) in &runs {
            b.extend(n.to_be_bytes());
            b.extend(d.to_be_bytes());
        }
        out.extend(full_box(b"stts", 0, 0, &b));

        if tr.cto.iter().any(|&c| c != 0) {
            let runs = rle(&tr.cto);
            let mut b = (runs.len() as u32).to_be_bytes().to_vec();
            for (n, c) in &runs {
                b.extend(n.to_be_bytes());
                b.extend(c.to_be_bytes());
            }
            let v = u8::from(tr.cto.iter().any(|&c| c < 0));
            out.extend(full_box(b"ctts", v, 0, &b));
        }

        if tr.sync.iter().any(|s| !s) {
            let mut idx: Vec<u32> = tr
                .sync
                .iter()
                .enumerate()
                .filter(|(_, s)| **s)
                .map(|(i, _)| i as u32 + 1)
                .collect();
            if idx.is_empty() {
                idx.push(1);
            }
            let mut b = (idx.len() as u32).to_be_bytes().to_vec();
            for i in idx {
                b.extend(i.to_be_bytes());
            }
            out.extend(full_box(b"stss", 0, 0, &b));
        }

        let mut b = Vec::new();
        let mut entries = 0u32;
        let mut last = None;
        for (i, (_, n)) in tr.chunks.iter().enumerate() {
            if last != Some(*n) {
                b.extend((i as u32 + 1).to_be_bytes());
                b.extend(n.to_be_bytes());
                b.extend(1u32.to_be_bytes());
                entries += 1;
                last = Some(*n);
            }
        }
        out.extend(full_box(
            b"stsc",
            0,
            0,
            &[&entries.to_be_bytes()[..], &b].concat(),
        ));

        let mut b = Vec::with_capacity(8 + 4 * tr.sizes.len());
        b.extend(0u32.to_be_bytes());
        b.extend((tr.sizes.len() as u32).to_be_bytes());
        for s in &tr.sizes {
            b.extend(s.to_be_bytes());
        }
        out.extend(full_box(b"stsz", 0, 0, &b));

        let mut b = Vec::with_capacity(4 + 8 * tr.chunks.len());
        b.extend((tr.chunks.len() as u32).to_be_bytes());
        for (off, _) in &tr.chunks {
            b.extend((base + off).to_be_bytes());
        }
        out.extend(full_box(b"co64", 0, 0, &b));
        Ok(out)
    }
}

fn rle<T: Copy + PartialEq>(v: &[T]) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for &x in v {
        match out.last_mut() {
            Some((n, y)) if *y == x => *n += 1,
            _ => out.push((1, x)),
        }
    }
    out
}

fn make_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend((body.len() as u32 + 8).to_be_bytes());
    out.extend(typ);
    out.extend(body);
    out
}

fn full_box(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 4);
    b.push(version);
    b.extend(&flags.to_be_bytes()[1..]);
    b.extend(body);
    make_box(typ, &b)
}

/// Copy of a `tkhd` with its duration set (movie timescale).
fn patch_tkhd(tkhd: &[u8], duration: u64) -> Result<Vec<u8>> {
    let mut out = tkhd.to_vec();
    let v = *out.get(8).context("short tkhd")?;
    if v == 1 {
        out.get_mut(36..44)
            .context("short tkhd")?
            .copy_from_slice(&duration.to_be_bytes());
    } else {
        out.get_mut(28..32)
            .context("short tkhd")?
            .copy_from_slice(&(duration.min(u32::MAX as u64) as u32).to_be_bytes());
    }
    Ok(out)
}

/// Where the next box header in a segment is, given its first bytes:
/// `(type, total size, header length)`.
pub fn box_header(buf: &[u8]) -> Option<([u8; 4], u64, usize)> {
    let size32 = u32::from_be_bytes(buf.get(0..4)?.try_into().ok()?) as u64;
    let typ: [u8; 4] = buf.get(4..8)?.try_into().ok()?;
    match size32 {
        1 => Some((
            typ,
            u64::from_be_bytes(buf.get(8..16)?.try_into().ok()?),
            16,
        )),
        n => Some((typ, n, 8)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(typ: &[u8; 4], v: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        full_box(typ, v, flags, body)
    }

    /// One video track (90 kHz), trex default duration 3000 and non-sync.
    fn init() -> Vec<u8> {
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(1000u32.to_be_bytes());
        mvhd.extend([0u8; 84]);
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(1u32.to_be_bytes());
        tkhd.extend([0u8; 68]);
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(90_000u32.to_be_bytes());
        mdhd.extend([0u8; 8]);
        let hdlr = full(
            b"hdlr",
            0,
            0,
            &[[0u8; 4], *b"vide", [0; 4], [0; 4], [0; 4]].concat(),
        );
        let stbl = make_box(b"stbl", &full(b"stsd", 0, 0, &0u32.to_be_bytes()));
        let minf = make_box(b"minf", &[full(b"vmhd", 0, 1, &[0; 8]), stbl].concat());
        let mdia = make_box(b"mdia", &[full(b"mdhd", 0, 0, &mdhd), hdlr, minf].concat());
        let trak = make_box(b"trak", &[full(b"tkhd", 0, 3, &tkhd), mdia].concat());
        let mut trex = 1u32.to_be_bytes().to_vec();
        for v in [1u32, 3000, 0, NON_SYNC] {
            trex.extend(v.to_be_bytes());
        }
        let mvex = make_box(b"mvex", &full(b"trex", 0, 0, &trex));
        let moov = make_box(b"moov", &[full(b"mvhd", 0, 0, &mvhd), trak, mvex].concat());
        [make_box(b"ftyp", b"isom\0\0\0\0isom"), moov].concat()
    }

    /// A moof with two samples (100 and 200 bytes), the first a keyframe,
    /// data right after the moof's mdat header.
    fn moof(tfdt: u64) -> Vec<u8> {
        let tfhd = full(b"tfhd", 0, 0x2_0000, &1u32.to_be_bytes());
        let tfdt = full(b"tfdt", 1, 0, &tfdt.to_be_bytes());
        let trun_len = 8 + 4 + 4 + 4 + 2 * 4 + 4;
        let traf_len = 8 + tfhd.len() + tfdt.len() + trun_len;
        let moof_len = 8 + 16 + traf_len;
        let mut trun = 2u32.to_be_bytes().to_vec();
        trun.extend((moof_len as u32 + 8).to_be_bytes()); // data offset
        trun.extend(0u32.to_be_bytes()); // first sample: sync
        trun.extend(100u32.to_be_bytes());
        trun.extend(200u32.to_be_bytes());
        let trun = full(b"trun", 0, 0x205, &trun);
        let traf = make_box(b"traf", &[tfhd, tfdt, trun].concat());
        let m = make_box(
            b"moof",
            &[full(b"mfhd", 0, 0, &1u32.to_be_bytes()), traf].concat(),
        );
        assert_eq!(m.len(), moof_len);
        m
    }

    fn stbl_box<'a>(buf: &'a [u8], typ: &[u8; 4]) -> &'a [u8] {
        fn walk<'a>(buf: &'a [u8], from: usize, to: usize, typ: &[u8; 4]) -> Option<&'a [u8]> {
            for b in children(buf, from, to).ok()? {
                if &b.typ == typ {
                    return Some(&buf[b.body..b.end]);
                }
                if [b"moov", b"trak", b"mdia", b"minf", b"stbl"].contains(&&b.typ)
                    && let Some(x) = walk(buf, b.body, b.end, typ)
                {
                    return Some(x);
                }
            }
            None
        }
        // Leave out the trailing mdat header: its box runs into the payload.
        walk(buf, 0, buf.len() - 16, typ).unwrap()
    }

    #[test]
    fn builds_a_seekable_index() {
        let mut ix = Indexer::new(parse_init(&init()).unwrap());
        // Two segments, each one moof + mdat (8-byte header + 300 bytes).
        let m = moof(0);
        let seg = (m.len() + 8 + 300) as u64;
        ix.add_moof(&moof(0), 0, 0, 0).unwrap();
        ix.add_moof(&moof(6000), seg, seg, 0).unwrap();
        let h = ix.header(2 * seg).unwrap();
        let base = h.len() as u64;
        // The mdat header at the end covers the whole payload.
        assert_eq!(&h[h.len() - 12..h.len() - 8], b"mdat");
        assert_eq!(
            u64::from_be_bytes(h[h.len() - 8..].try_into().unwrap()),
            16 + 2 * seg
        );

        let co64 = stbl_box(&h, b"co64");
        let first = u64::from_be_bytes(co64[8..16].try_into().unwrap());
        let second = u64::from_be_bytes(co64[16..24].try_into().unwrap());
        assert_eq!(first, base + m.len() as u64 + 8);
        assert_eq!(second, base + seg + m.len() as u64 + 8);
        let stsz = stbl_box(&h, b"stsz");
        assert_eq!(u32::from_be_bytes(stsz[8..12].try_into().unwrap()), 4);
        // Keyframes: samples 1 and 3.
        let stss = stbl_box(&h, b"stss");
        assert_eq!(&stss[4..16], &[0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 3]);
        // stts: 4 samples of 3000.
        let stts = stbl_box(&h, b"stts");
        assert_eq!(&stts[4..16], &[0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0x0b, 0xb8]);
    }

    #[test]
    fn rle_runs() {
        assert_eq!(rle(&[1, 1, 2, 2, 2, 1]), vec![(2, 1), (3, 2), (1, 1)]);
    }

    #[test]
    fn reads_box_headers() {
        let b = make_box(b"moof", &[0; 4]);
        assert_eq!(box_header(&b), Some((*b"moof", 12, 8)));
        let mut big = vec![0, 0, 0, 1];
        big.extend(b"mdat");
        big.extend(5_000_000_000u64.to_be_bytes());
        assert_eq!(box_header(&big), Some((*b"mdat", 5_000_000_000, 16)));
    }
}
