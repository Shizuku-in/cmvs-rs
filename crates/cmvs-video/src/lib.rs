//! MGV1's Ogg/Theora stream, with bounded I/O and explicit nominal-frame mapping.
//! Pure Rust and window-free, so every host can install [`TheoraFactory`], or
//! [`PrefetchTheoraFactory`] for bounded worker-thread lookahead during playback.
mod prefetch;
mod theora;
mod yuv;
use cmvs_core::{
    FormatError, MAX_PAYLOAD, format::mgv, format::mgv::MgvIndex, format::mgv::ReadSeek,
    render::raster::RgbaImage,
};
use ogg::PacketReader;
pub use prefetch::PrefetchTheoraFactory;
use std::{
    error::Error,
    fmt,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use theora::{Decoder as FrameDecoder, Ident as TheoraIdentHeader};

#[derive(Debug, Default)]
pub struct TheoraFactory;
impl mgv::DecoderFactory for TheoraFactory {
    fn open(
        &self,
        reader: Box<dyn ReadSeek>,
        index: &MgvIndex,
    ) -> Result<Box<dyn mgv::Decoder>, Box<dyn Error + Send + Sync>> {
        Ok(Box::new(TheoraStream::open(reader, index)?))
    }
}

/// Bytes the next Ogg packet may still read; shared with the packet reader's section.
#[derive(Clone)]
struct Budget(Arc<AtomicUsize>);
impl Budget {
    fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
    fn set(&self, value: usize) {
        self.0.store(value, Ordering::Relaxed);
    }
}

struct VideoSection {
    reader: Box<dyn ReadSeek>,
    start: u64,
    size: u64,
    position: u64,
    budget: Budget,
}
impl Read for VideoSection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = buf.len().min((self.size - self.position) as usize);
        if size == 0 {
            return Ok(0);
        }
        if self.budget.get() == 0 {
            return Err(io::Error::other("Theora packet exceeds research limit"));
        }
        let size = size.min(self.budget.get());
        let read = self.reader.read(&mut buf[..size])?;
        self.position += read as u64;
        self.budget.set(self.budget.get() - read);
        Ok(read)
    }
}
impl Seek for VideoSection {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        let position = match offset {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::Current(n) => i128::from(self.position) + i128::from(n),
            SeekFrom::End(n) => i128::from(self.size) + i128::from(n),
        };
        if position < 0 || position > i128::from(self.size) {
            return Err(io::Error::other("seek outside MGV video stream"));
        }
        self.reader
            .seek(SeekFrom::Start(self.start + position as u64))?;
        self.position = position as u64;
        Ok(self.position)
    }
}

pub struct TheoraStream {
    index: MgvIndex,
    packets: PacketReader<VideoSection>,
    budget: Budget,
    decoder: FrameDecoder,
    ident: TheoraIdentHeader,
    next_packet: u32,
    serial: u32,
    /// The last two converted packets: the frame on screen and, after a prefetch, the
    /// next one. Duplicate nominal frames reuse the on-screen packet without a replay.
    recent: [Option<(u32, RgbaImage)>; 2],
    failed: bool,
}
impl fmt::Debug for TheoraStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TheoraStream")
            .field("next_packet", &self.next_packet)
            .finish_non_exhaustive()
    }
}
fn codec<T>(result: Result<T, FormatError>) -> Result<T, Box<dyn Error + Send + Sync>> {
    result.map_err(|e| format!("Theora decode: {e}").into())
}
impl TheoraStream {
    pub fn open(
        mut reader: Box<dyn ReadSeek>,
        index: &MgvIndex,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if index.frames.is_empty() {
            return Err(FormatError("MGV frame map is empty").into());
        }
        reader.seek(SeekFrom::Start(index.video_offset))?;
        let budget = Budget(Arc::new(AtomicUsize::new(MAX_PAYLOAD)));
        let section = VideoSection {
            reader,
            start: index.video_offset,
            size: u64::from(index.video_size),
            position: 0,
            budget: budget.clone(),
        };
        let mut packets = PacketReader::new(section);
        let (ident, decoder, serial) = Self::headers(&mut packets, &budget, index)?;
        Ok(Self {
            index: index.clone(),
            packets,
            budget,
            decoder,
            ident,
            next_packet: 0,
            serial,
            recent: [None, None],
            failed: false,
        })
    }
    fn headers(
        packets: &mut PacketReader<VideoSection>,
        budget: &Budget,
        index: &MgvIndex,
    ) -> Result<(TheoraIdentHeader, FrameDecoder, u32), Box<dyn Error + Send + Sync>> {
        budget.set(MAX_PAYLOAD);
        let packet = packets.read_packet_expected()?;
        let serial = packet.stream_serial();
        let ident = codec(TheoraIdentHeader::parse(&packet.data))?;
        let container = (u32::from(index.width), u32::from(index.height));
        if (container != (ident.picw, ident.pich)
            && container != (ident.width as u32, ident.height as u32))
            || u64::from(ident.frn) * u64::from(index.rate_time)
                != u64::from(index.rate) * u64::from(ident.frd)
            || ident.width as u64 * ident.height as u64 * 4 > MAX_PAYLOAD as u64
        {
            return Err(FormatError("MGV/Theora geometry, rate or pixel format mismatch").into());
        }
        budget.set(MAX_PAYLOAD);
        let comment = packets.read_packet_expected()?;
        codec(theora::comments(&comment.data))?;
        budget.set(MAX_PAYLOAD);
        let setup = packets.read_packet_expected()?;
        if comment.stream_serial() != serial || setup.stream_serial() != serial {
            return Err(FormatError("MGV Theora headers change Ogg serial").into());
        }
        let decoder = codec(FrameDecoder::new(&ident, &setup.data))?;
        Ok((ident, decoder, serial))
    }
    fn reset(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.budget.set(MAX_PAYLOAD);
        self.packets.seek_bytes(SeekFrom::Start(0))?;
        let (ident, decoder, serial) = Self::headers(&mut self.packets, &self.budget, &self.index)?;
        self.ident = ident;
        self.decoder = decoder;
        self.serial = serial;
        self.next_packet = 0;
        self.recent = [None, None];
        self.failed = false;
        Ok(())
    }
    fn recent(&self, packet: u32) -> Option<&RgbaImage> {
        self.recent
            .iter()
            .flatten()
            .find(|(p, _)| *p == packet)
            .map(|(_, image)| image)
    }
    /// Decodes and converts the packet after the last decoded one, so a later
    /// [`mgv::Decoder::frame`] for it returns at once. A failure surfaces on that call.
    pub fn prefetch(&mut self) {
        if !self.failed && self.next_packet < self.index.packet_count() {
            let _ = self.decode_through(self.next_packet);
        }
    }
    /// Decode through an Ogg packet, including all inter-frame dependencies.
    fn decode_through(&mut self, target: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.failed && self.recent(target).is_some() {
            return Ok(());
        }
        if self.failed || target < self.next_packet {
            self.reset()?;
        }
        while self.next_packet <= target {
            let packet = self.next_packet;
            self.decode_packet()?;
            if packet == target {
                let image = to_rgba(&self.ident, self.decoder.current_frame(), &self.index)?;
                self.recent.rotate_left(1);
                self.recent[1] = Some((target, image));
            }
        }
        Ok(())
    }
    fn decode_packet(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.failed = true;
        self.budget.set(MAX_PAYLOAD);
        let packet = self.packets.read_packet_expected()?;
        if packet.stream_serial() != self.serial {
            return Err(FormatError("MGV video changes Ogg serial").into());
        }
        codec(self.decoder.decode_frame(&packet.data))?;
        self.next_packet += 1;
        self.failed = false;
        Ok(())
    }
    fn prefetch_yuv(&mut self) -> Result<theora::Frame, Box<dyn Error + Send + Sync>> {
        self.decode_packet()?;
        self.recent = [None, None];
        Ok(self.decoder.current_frame().clone())
    }
}
impl mgv::Decoder for TheoraStream {
    fn frame(&mut self, frame: u32) -> Result<RgbaImage, Box<dyn Error + Send + Sync>> {
        let target = self
            .index
            .frames
            .get(frame as usize)
            .ok_or(FormatError("MGV nominal frame out of range"))?
            .packet;
        self.decode_through(u32::from(target))?;
        Ok(self
            .recent(u32::from(target))
            .ok_or(FormatError("MGV decoded frame unavailable"))?
            .clone())
    }
    fn finish(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.failed || self.next_packet < self.index.packet_count() {
            self.decode_through(self.index.packet_count() - 1)?;
        }
        self.failed = true;
        self.budget.set(MAX_PAYLOAD);
        if self.packets.read_packet()?.is_some() {
            return Err(FormatError("MGV video has packets beyond the frame table").into());
        }
        self.failed = false;
        Ok(())
    }
}

fn to_rgba(
    ident: &TheoraIdentHeader,
    frame: &theora::Frame,
    index: &MgvIndex,
) -> Result<RgbaImage, FormatError> {
    // Some MGV headers describe the padded coding surface (e.g. 1920x1088),
    // which the native DLL returns in full, including pixels outside the picture.
    let width = usize::from(index.width);
    let height = usize::from(index.height);
    let picture = (u32::from(index.width), u32::from(index.height)) == (ident.picw, ident.pich);
    let [left, bottom] = if picture {
        [usize::from(ident.picx), usize::from(ident.picy)]
    } else {
        [0, 0]
    };
    let yw = ident.width;
    let cw = ident.width / 2;
    const BOUNDS: &str = "Theora planes smaller than the MGV picture";
    let mut rgba = vec![0; width * height * 4];
    let row_stride = width * 4;
    let odd_left = left % 2 == 1;
    let chroma_left = left / 2;
    let chroma_right = (left + width).div_ceil(2);
    let mut row = 0usize;
    while row < height {
        // Theora rows run bottom-up.
        let y = bottom + height - 1 - row;
        let chroma = (y / 2) * cw + chroma_left..(y / 2) * cw + chroma_right;
        let cb = frame.planes[1]
            .get(chroma.clone())
            .ok_or(FormatError(BOUNDS))?;
        let cr = frame.planes[2].get(chroma).ok_or(FormatError(BOUNDS))?;
        if row + 1 < height && (y & 1) == 1 {
            let luma0 = frame.planes[0]
                .get(y * yw + left..y * yw + left + width)
                .ok_or(FormatError(BOUNDS))?;
            let y1 = y - 1;
            let luma1 = frame.planes[0]
                .get(y1 * yw + left..y1 * yw + left + width)
                .ok_or(FormatError(BOUNDS))?;
            let (out0, out1) =
                rgba[row * row_stride..(row + 2) * row_stride].split_at_mut(row_stride);
            yuv::convert_row_pair(luma0, luma1, cb, cr, out0, out1, odd_left);
            row += 2;
        } else {
            let luma = frame.planes[0]
                .get(y * yw + left..y * yw + left + width)
                .ok_or(FormatError(BOUNDS))?;
            let out = &mut rgba[row * row_stride..(row + 1) * row_stride];
            yuv::convert_row(luma, cb, cr, out, odd_left);
            row += 1;
        }
    }
    RgbaImage::new(u32::from(index.width), u32::from(index.height), rgba)
}

/// Converts planar YUV 4:2:0 buffers (top-down row order, BT.601 limited range) into RGBA.
///
/// Dimensions must be even, positive, and fit within [`cmvs_core::MAX_PAYLOAD`].
pub fn convert_yuv420_planar(
    width: u32,
    height: u32,
    y: &[u8],
    u: &[u8],
    v: &[u8],
) -> Result<RgbaImage, FormatError> {
    let w = usize::try_from(width).map_err(|_| FormatError("YUV420 width overflow"))?;
    let h = usize::try_from(height).map_err(|_| FormatError("YUV420 height overflow"))?;
    if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return Err(FormatError(
            "YUV420 dimensions must be positive even integers",
        ));
    }
    let rgba_len = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&len| len <= MAX_PAYLOAD)
        .ok_or(FormatError("YUV420 frame exceeds payload limit"))?;
    let cw = w / 2;
    let ch = h / 2;
    if y.len() != w * h || u.len() != cw * ch || v.len() != cw * ch {
        return Err(FormatError("YUV420 plane length does not match dimensions"));
    }
    let mut rgba = vec![0; rgba_len];
    let row_stride = w * 4;
    for pair in 0..ch {
        let y_row = pair * 2;
        let luma0 = &y[y_row * w..(y_row + 1) * w];
        let luma1 = &y[(y_row + 1) * w..(y_row + 2) * w];
        let cb = &u[pair * cw..(pair + 1) * cw];
        let cr = &v[pair * cw..(pair + 1) * cw];
        let (out0, out1) =
            rgba[y_row * row_stride..(y_row + 2) * row_stride].split_at_mut(row_stride);
        yuv::convert_row_pair(luma0, luma1, cb, cr, out0, out1, false);
    }
    RgbaImage::new(width, height, rgba)
}

/// Internal DSP and YUV kernel entry points used by `cmvs-bench`. Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench_kernels {
    pub fn yuv_convert_row(luma: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8], odd_left: bool) {
        crate::yuv::convert_row(luma, cb, cr, out, odd_left);
    }

    pub fn yuv_convert_row_pair(
        luma0: &[u8],
        luma1: &[u8],
        cb: &[u8],
        cr: &[u8],
        out0: &mut [u8],
        out1: &mut [u8],
        odd_left: bool,
    ) {
        crate::yuv::convert_row_pair(luma0, luma1, cb, cr, out0, out1, odd_left);
    }

    pub fn theora_inter_dc(
        dst: &mut [u8],
        stride: usize,
        first: &[u8],
        second: Option<&[u8]>,
        dc: i16,
    ) {
        crate::theora::dsp::inter_dc(dst, stride, first, second, dc);
    }

    pub fn theora_intra_sparse2(dst: &mut [u8], stride: usize, c0: i16, c1: i16, c8: i16) {
        crate::theora::dsp::intra_sparse2(dst, stride, c0, c1, c8);
    }

    pub fn theora_inter_sparse2(
        dst: &mut [u8],
        stride: usize,
        first: &[u8],
        second: Option<&[u8]>,
        c0: i16,
        c1: i16,
        c8: i16,
    ) {
        crate::theora::dsp::inter_sparse2(dst, stride, first, second, c0, c1, c8);
    }

    pub fn theora_intra_sparse4(dst: &mut [u8], stride: usize, coeffs: &[i16; 10]) {
        crate::theora::dsp::intra_sparse4(dst, stride, coeffs);
    }

    pub fn theora_inter_sparse4(
        dst: &mut [u8],
        stride: usize,
        first: &[u8],
        second: Option<&[u8]>,
        coeffs: &[i16; 10],
    ) {
        crate::theora::dsp::inter_sparse4(dst, stride, first, second, coeffs);
    }

    pub fn theora_intra_full(dst: &mut [u8], stride: usize, coeffs: &[i16; 64]) {
        crate::theora::dsp::intra_full(dst, stride, coeffs);
    }

    pub fn theora_inter_full(
        dst: &mut [u8],
        stride: usize,
        first: &[u8],
        second: Option<&[u8]>,
        coeffs: &[i16; 64],
    ) {
        crate::theora::dsp::inter_full(dst, stride, first, second, coeffs);
    }

    pub fn theora_filter_h(pixels: &mut [u8], start: usize, stride: usize, limit: u8) {
        crate::theora::dsp::filter_h(pixels, start, stride, limit);
    }

    pub fn theora_filter_v(pixels: &mut [u8], start: usize, stride: usize, limit: u8) {
        crate::theora::dsp::filter_v(pixels, start, stride, limit);
    }
}
