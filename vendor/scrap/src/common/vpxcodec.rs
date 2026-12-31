// https://github.com/astraw/vpx-encode
// https://github.com/astraw/env-libvpx-sys
// https://github.com/rust-av/vpx-rs/blob/master/src/decoder.rs
// https://github.com/chromium/chromium/blob/e7b24573bc2e06fed4749dd6b6abfce67f29052f/media/video/vpx_video_encoder.cc#L522

use hbb_common::anyhow::{anyhow, Context};
use hbb_common::log;
use hbb_common::ResultType;
use base::message_proto::{Chroma, EncodedVideoFrame, EncodedVideoFrames, VideoFrame};

use crate::codec::{base_bitrate, codec_thread_num, EncoderApi};
use crate::{EncodeInput, EncodeYuvFormat, GoogleImage, Pixfmt, STRIDE_ALIGN};

// #95: `VP9E_CONTENT_SCREEN` is a variant of the generated `vp9e_tune_content`
// enum, not a module-level constant, so the glob import does not reach it.
use super::vpx::{vp8e_enc_control_id::*, vp9e_tune_content::VP9E_CONTENT_SCREEN, vpx_codec_err_t::*, *};
use crate::{generate_call_macro, generate_call_ptr_macro, Error, Result};
use hbb_common::bytes::Bytes;
use std::os::raw::{c_int, c_uint};
use std::{ptr, slice};

generate_call_macro!(call_vpx, false);
generate_call_ptr_macro!(call_vpx_ptr);

#[derive(Debug)]
pub struct VpxNoOutput;

impl std::fmt::Display for VpxNoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no valid frame")
    }
}

impl std::error::Error for VpxNoOutput {}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum VpxVideoCodecId {
    VP8,
    VP9,
}

impl Default for VpxVideoCodecId {
    fn default() -> VpxVideoCodecId {
        VpxVideoCodecId::VP9
    }
}

/// How the encoder spends its bitrate budget (#92).
///
/// This has to be decided **at open time**: libvpx's
/// `vpx_codec_enc_config_set` refuses a change of `rc_end_usage` on a live
/// encoder (it validates the field against the config it was initialised
/// with), so the caller picks a mode here and reopens the encoder to switch.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum VpxRateControl {
    /// Constant bitrate: libvpx targets `rc_target_bitrate` and chooses
    /// quantizers to land on it. Predictable network load, which is what a
    /// remote desktop wants.
    #[default]
    Cbr,
    /// Constant quality (`VPX_CQ`): quantizers are pinned at `cq_level` and the
    /// bitrate target is only a ceiling. Sharper stills and text; the bitrate
    /// then follows the content instead of the other way round.
    Cq,
}

pub struct VpxEncoder {
    ctx: vpx_codec_ctx_t,
    width: usize,
    height: usize,
    id: VpxVideoCodecId,
    i444: bool,
    yuvfmt: EncodeYuvFormat,
    /// #94: a forced keyframe waiting to be attached to the next encode call.
    ///
    /// The old path used `VP8E_SET_FRAME_FLAGS`, which a VP9 context rejects —
    /// so on VP9 the periodic/PLI keyframe would have silently stopped working
    /// and only the `kf_max_dist` backstop would remain. `VPX_EFLAG_FORCE_KF` at
    /// encode time is the codec-neutral way to say the same thing.
    force_kf: bool,
}

pub struct VpxDecoder {
    ctx: vpx_codec_ctx_t,
}

impl EncoderApi for VpxEncoder {
    fn new(cfg: crate::codec::EncoderCfg, i444: bool) -> ResultType<Self>
    where
        Self: Sized,
    {
        match cfg {
            crate::codec::EncoderCfg::VPX(config) => {
                let i = match config.codec {
                    VpxVideoCodecId::VP8 => call_vpx_ptr!(vpx_codec_vp8_cx()),
                    VpxVideoCodecId::VP9 => call_vpx_ptr!(vpx_codec_vp9_cx()),
                };
                let mut c = unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                call_vpx!(vpx_codec_enc_config_default(i, &mut c, 0));

                // https://www.webmproject.org/docs/encoder-parameters/
                // default: c.rc_min_quantizer = 0, c.rc_max_quantizer = 63
                // try rc_resize_allowed later

                c.g_w = config.width;
                c.g_h = config.height;
                c.g_timebase.num = 1;
                c.g_timebase.den = 1000; // Output timestamp precision
                c.rc_undershoot_pct = 95;
                // When the data buffer falls below this percentage of fullness, a dropped frame is indicated. Set the threshold to zero (0) to disable this feature.
                // #53: frame dropping is disabled (0) for the cloud-game stream: a dropped
                // P-frame breaks the receiver's reference chain (the browser then shows a
                // stale/artifacting picture and can only recover via a keyframe). The cost
                // is lower per-frame quality under CBR, which a LAN bitrate budget absorbs.
                c.rc_dropframe_thresh = 0;
                // #53: dedicated cloud-game streamer — the stock `codec_thread_num`
                // heuristic (RustDesk) intentionally *starves* the encoder to 1
                // thread under load (it assumes a shared desktop). Here the encoder
                // should own the machine: size libvpx threads from the vCPU count
                // (capped at 4; VP8 row/token-partition parallelism tops out around
                // there) so 1080p@60fps software encoding can actually keep up.
                c.g_threads =
                    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(4) as _;
                // #95: lookahead off, for both codecs. VP8's default is already
                // 0 (`vp8/vp8_cx_iface.c:1346`), but VP9's is **25**
                // (`vp9/vp9_cx_iface.c:2197`) — libvpx ships VP9 in "good
                // quality" mode, where the encoder holds 25 frames before it
                // emits anything. That is up to 0.4 s of pure added latency at
                // 60 fps (0.8 s at 30), and it is invisible until measured: the
                // `effective:` line reads `lag=25` and the picture is simply
                // late. Realtime wants 0, and `RANGE_CHECK_HI(.., MAX_LAG_BUFFERS)`
                // only caps the top, so 0 is accepted.
                c.g_lag_in_frames = 0;
                // #95: 0 = off. See `VpxTuning` for why this is not "better
                // error resilience" but "every frame self-contained": on a link
                // that already recovers through NACK and a PLI-driven keyframe,
                // paying for self-containment in every frame is pure waste.
                c.g_error_resilient = if config.tuning.error_resilient {
                    VPX_ERROR_RESILIENT_DEFAULT
                } else {
                    0
                };
                // #95: the rate controller's buffer window. libvpx defaults to
                // 6000/4000/5000 ms, which lets it bank a surplus across a
                // static desktop and then blow it on the next explosion.
                // Clamped to libvpx's own accepted range so a bad caller cannot
                // make `vpx_codec_enc_init` fail at open time.
                c.rc_buf_sz = config.tuning.buf_sz_ms.clamp(200, 60_000);
                c.rc_buf_initial_sz = config
                    .tuning
                    .buf_initial_ms
                    .clamp(200, c.rc_buf_sz);
                c.rc_buf_optimal_sz = config
                    .tuning
                    .buf_optimal_ms
                    .clamp(200, c.rc_buf_sz);
                // https://developers.google.com/media/vp9/bitrate-modes/
                // Constant Bitrate mode (CBR) is recommended for live streaming with VP9.
                //
                // #92: unless the caller asked for constant quality, in which
                // case the quantizer is pinned instead and the bitrate below is
                // only the ceiling.
                c.rc_end_usage = match config.rc {
                    VpxRateControl::Cbr => vpx_rc_mode::VPX_CBR,
                    VpxRateControl::Cq => vpx_rc_mode::VPX_CQ,
                };
                if let Some(keyframe_interval) = config.keyframe_interval {
                    c.kf_min_dist = 0;
                    c.kf_max_dist = keyframe_interval as _;
                } else {
                    c.kf_mode = vpx_kf_mode::VPX_KF_DISABLED; // reduce bandwidth a lot
                }

                let cq_level = config.cq_level.min(63);
                let (q_min, q_max) = match config.rc {
                    VpxRateControl::Cbr => Self::calc_q_values(config.quality),
                    VpxRateControl::Cq => (cq_level, cq_level),
                };
                c.rc_min_quantizer = q_min;
                c.rc_max_quantizer = q_max;
                c.rc_target_bitrate =
                    Self::bitrate(config.width as _, config.height as _, config.quality);
                // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp9/common/vp9_enums.h#29
                // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp8/vp8_cx_iface.c#282
                c.g_profile = if i444 && config.codec == VpxVideoCodecId::VP9 {
                    1
                } else {
                    0
                };

                /*
                The VPX encoder supports two-pass encoding for rate control purposes.
                In two-pass encoding, the entire encoding process is performed twice.
                The first pass generates new control parameters for the second pass.

                This approach enables the best PSNR at the same bit rate.
                */

                let mut ctx = Default::default();
                call_vpx!(vpx_codec_enc_init_ver(
                    &mut ctx,
                    i,
                    &c,
                    0,
                    VPX_ENCODER_ABI_VERSION as _
                ));

                if config.codec == VpxVideoCodecId::VP9 {
                    // set encoder internal speed settings
                    // in ffmpeg, it is --speed option
                    /*
                    set to 0 or a positive value 1-16, the codec will try to adapt its
                    complexity depending on the time it spends encoding. Increasing this
                    number will make the speed go up and the quality go down.
                    Negative values mean strict enforcement of this
                    while positive values are adaptive
                    */
                    /* https://developers.google.com/media/vp9/live-encoding
                    Speed 5 to 8 should be used for live / real-time encoding.
                    Lower numbers (5 or 6) are higher quality but require more CPU power.
                    Higher numbers (7 or 8) will be lower quality but more manageable for lower latency
                    use cases and also for lower CPU power devices such as mobile.
                    */
                    // #95: VP9 默认 cpu_used=7（与下方 VP8 的默认 12 不同，别再被旧注释里的
                    // “7 是 VP8 默认”误导）；`cpu_used` 只用于 A/B，不配置时保持 7。
                    let cpu_used = config.tuning.cpu_used.unwrap_or(7);
                    call_vpx!(vpx_codec_control_(&mut ctx, VP8E_SET_CPUUSED as _, cpu_used,));
                    // set row level multi-threading
                    /*
                    as some people in comments and below have already commented,
                    more recent versions of libvpx support -row-mt 1 to enable tile row
                    multi-threading. This can increase the number of tiles by up to 4x in VP9
                    (since the max number of tile rows is 4, regardless of video height).
                    To enable this, use -tile-rows N where N is the number of tile rows in
                    log2 units (so -tile-rows 1 means 2 tile rows and -tile-rows 2 means 4 tile
                    rows). The total number of active threads will then be equal to
                    $tile_rows * $tile_columns
                    */
                    call_vpx!(vpx_codec_control_(
                        &mut ctx,
                        VP9E_SET_ROW_MT as _,
                        1 as c_int
                    ));

                    // #95: 4 is left as-is on purpose. libvpx clamps it to what
                    // the width allows (`get_max_log2_tile_cols`, min tile width
                    // 256px), so 1920px lands on 2 either way; changing it would
                    // be a no-op dressed as tuning.
                    call_vpx!(vpx_codec_control_(
                        &mut ctx,
                        VP9E_SET_TILE_COLUMNS as _,
                        4 as c_int
                    ));

                    // #95: the one thing libvpx has *for desktops*. Palette
                    // coding and intra-block-copy are the tools a screen of flat
                    // panels and text wants, and they are off by default because
                    // the generic path assumes camera footage.
                    if config.tuning.screen_content {
                        Self::tune(
                            &mut ctx,
                            VP9E_SET_TUNE_CONTENT as i32,
                            VP9E_CONTENT_SCREEN as c_int,
                        );
                    }
                    if config.tuning.max_inter_pct > 0 {
                        Self::tune(
                            &mut ctx,
                            VP9E_SET_MAX_INTER_BITRATE_PCT as i32,
                            config.tuning.max_inter_pct as c_int,
                        );
                    }
                } else if config.codec == VpxVideoCodecId::VP8 {
                    // https://github.com/webmproject/libvpx/blob/972149cafeb71d6f08df89e91a0130d6a38c4b15/vpx/vp8cx.h#L172
                    // https://groups.google.com/a/webmproject.org/g/webm-discuss/c/DJhSrmfQ61M
                    // VP8 默认 cpu_used=12（VP9 分支为 7）；两者共用 tuning.cpu_used，
                    // 只有显式配置时才会走同一个覆盖值。
                    let cpu_used = config.tuning.cpu_used.unwrap_or(12);
                    call_vpx!(vpx_codec_control_(&mut ctx, VP8E_SET_CPUUSED as _, cpu_used,));
                    // #92: in CQ mode the quantizer is the whole point, so state
                    // it as the CQ level too (chromium's vpx_video_encoder.cc
                    // sets it alongside rc_end_usage). Without this libvpx still
                    // runs its rate-control loop and the picture's quality drifts
                    // with the content instead of staying at `cq_level`.
                    if config.rc == VpxRateControl::Cq {
                        call_vpx!(vpx_codec_control_(
                            &mut ctx,
                            VP8E_SET_CQ_LEVEL as _,
                            cq_level as c_int,
                        ));
                    }
                }

                // #95: intra-frame cap, shared by both codecs (VP9 accepts the
                // VP8 control id). An un-capped I-frame at 1080p is 100-200 KB,
                // which a jitter buffer has to swallow in one go.
                if config.tuning.max_intra_pct > 0 {
                    Self::tune(
                        &mut ctx,
                        VP8E_SET_MAX_INTRA_BITRATE_PCT as i32,
                        config.tuning.max_intra_pct as c_int,
                    );
                }

                let enc = Self {
                    ctx,
                    width: config.width as _,
                    height: config.height as _,
                    id: config.codec,
                    i444,
                    yuvfmt: Self::get_yuvfmt(config.width, config.height, i444),
                    force_kf: false,
                };
                // #95: read back what libvpx kept, not what was asked for.
                log::info!(
                    "{:?} encoder ready, tuning {:?}: {}",
                    config.codec,
                    config.tuning,
                    enc.describe()
                );
                Ok(enc)
            }
            _ => Err(anyhow!("encoder type mismatch")),
        }
    }

    fn encode_to_message(&mut self, input: EncodeInput, ms: i64) -> ResultType<VideoFrame> {
        let mut frames = Vec::new();
        for ref frame in self
            .encode(ms, input.yuv()?, STRIDE_ALIGN)
            .with_context(|| "Failed to encode")?
        {
            frames.push(VpxEncoder::create_frame(frame));
        }
        for ref frame in self.flush().with_context(|| "Failed to flush")? {
            frames.push(VpxEncoder::create_frame(frame));
        }

        // to-do: flush periodically, e.g. 1 second
        if frames.len() > 0 {
            Ok(VpxEncoder::create_video_frame(self.id, frames))
        } else {
            Err(VpxNoOutput.into())
        }
    }

    /// #7 (M7): `VP8E_SET_ACTIVEMAP` — one byte per 16x16 macroblock, 1 =
    /// coded, 0 = skip. VP9 accepts the same control id as VP8 (both ifaces
    /// implement it in libvpx), so a still frame can be expressed as "every
    /// block is unchanged" instead of re-running the full residual search over
    /// 5 million pixels. libvpx copies the map at control time, so the buffer
    /// only has to live for this call.
    fn set_active_map(&mut self, active: bool) -> ResultType<()> {
        let rows = (self.height.div_ceil(16)).max(1);
        let cols = (self.width.div_ceil(16)).max(1);
        let mut map = vec![u8::from(active); rows * cols];
        let mut am = super::vpx::vpx_active_map_t {
            active_map: map.as_mut_ptr(),
            rows: rows as c_uint,
            cols: cols as c_uint,
        };
        let rc = unsafe {
            vpx_codec_control_(&mut self.ctx, VP8E_SET_ACTIVEMAP as _, &mut am)
        };
        if rc != VPX_CODEC_OK {
            hbb_common::anyhow::bail!(
                "VP8E_SET_ACTIVEMAP(active={active}) rejected: {rc:?}"
            );
        }
        Ok(())
    }

    /// #131: `VP8E_SET_STATIC_THRESHOLD`. The encoder reports a rejected
    /// control instead of silently ignoring it, so the caller can fall back to
    /// a plain encode on backends that do not implement it.
    fn set_static_threshold(&mut self, v: u32) -> ResultType<()> {
        let mut arg: c_uint = v;
        let rc = unsafe {
            vpx_codec_control_(&mut self.ctx, VP8E_SET_STATIC_THRESHOLD as _, &mut arg)
        };
        if rc != VPX_CODEC_OK {
            hbb_common::anyhow::bail!("VP8E_SET_STATIC_THRESHOLD({v}) rejected: {rc:?}");
        }
        Ok(())
    }

    fn yuvfmt(&self) -> crate::EncodeYuvFormat {
        self.yuvfmt.clone()
    }

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool {
        false
    }

    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        let mut c = unsafe { *self.ctx.config.enc.to_owned() };
        let (q_min, q_max) = Self::calc_q_values(ratio);
        c.rc_min_quantizer = q_min;
        c.rc_max_quantizer = q_max;
        c.rc_target_bitrate = Self::bitrate(self.width as _, self.height as _, ratio);
        call_vpx!(vpx_codec_enc_config_set(&mut self.ctx, &c));
        Ok(())
    }

    /// #92: bitrate ceiling only. `rc_min_quantizer` / `rc_max_quantizer` are
    /// read back from the live config and written back untouched, so a CQ
    /// encoder keeps its pinned quantizer while the ceiling moves.
    fn set_target_bitrate(&mut self, kbps: u32) -> ResultType<()> {
        let mut c = unsafe { *self.ctx.config.enc.to_owned() };
        c.rc_target_bitrate = kbps.max(1);
        call_vpx!(vpx_codec_enc_config_set(&mut self.ctx, &c));
        Ok(())
    }

    fn force_keyframe(&mut self) -> ResultType<()> {
        // #94: flagged for the next `vpx_codec_encode`, not applied through a
        // control. `VP8E_SET_FRAME_FLAGS` is a VP8-only control (chromium's
        // vpx_video_encoder.cc uses it for request_keyframe/PLI on VP8), and a
        // VP9 context answers it with `VPX_CODEC_UNSUP_BITSTREAM` — which, in a
        // `call_vpx!`, would turn every PLI and every periodic keyframe into a
        // warning while the reference chain drifted.
        self.force_kf = true;
        Ok(())
    }

    fn bitrate(&self) -> u32 {
        let c = unsafe { *self.ctx.config.enc.to_owned() };
        c.rc_target_bitrate
    }

    fn support_changing_quality(&self) -> bool {
        true
    }

    fn latency_free(&self) -> bool {
        true
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn effective_config(&self) -> String {
        self.describe()
    }

    fn disable(&self) {}
}

impl VpxEncoder {
    /// #95: apply an optional tuning control.
    ///
    /// Deliberately *not* `call_vpx!`: that macro returns `Err`, and an encoder
    /// that refuses to open is a dead session. A tuning control is an
    /// optimisation — if a future libvpx drops one, the stream must keep
    /// running at the old quality rather than not run at all.
    fn tune(ctx: &mut vpx_codec_ctx_t, id: i32, val: c_int) {
        let rc = unsafe { vpx_codec_control_(ctx, id as _, val) };
        if rc != VPX_CODEC_OK {
            log::warn!("optional vpx control {id} = {val} rejected ({rc:?}); keeping libvpx default");
        }
    }

    /// #95: what libvpx actually ended up with, read back from the live
    /// context rather than echoed from the request.
    ///
    /// This exists because the interesting failures here are silent: a control
    /// id the build does not know, a value libvpx clamps, a config that
    /// `enc_config_set` reverted. `ctx.config.enc` is the encoder's own copy,
    /// so anything printed here is in force.
    pub fn describe(&self) -> String {
        let c = unsafe { *self.ctx.config.enc };
        format!(
            "threads={} lag={} buf={}/{}/{}ms err_res={} bitrate={}kbps q={}..{}",
            c.g_threads,
            c.g_lag_in_frames,
            c.rc_buf_sz,
            c.rc_buf_initial_sz,
            c.rc_buf_optimal_sz,
            c.g_error_resilient,
            c.rc_target_bitrate,
            c.rc_min_quantizer,
            c.rc_max_quantizer
        )
    }

    pub fn encode<'a>(&'a mut self, pts: i64, data: &[u8], stride_align: usize) -> Result<EncodeFrames<'a>> {
        let bpp = if self.i444 { 24 } else { 12 };
        if data.len() < self.width * self.height * bpp / 8 {
            return Err(Error::FailedCall("len not enough".to_string()));
        }
        let fmt = if self.i444 {
            vpx_img_fmt::VPX_IMG_FMT_I444
        } else {
            vpx_img_fmt::VPX_IMG_FMT_I420
        };

        let mut image = Default::default();
        call_vpx_ptr!(vpx_img_wrap(
            &mut image,
            fmt,
            self.width as _,
            self.height as _,
            stride_align as _,
            data.as_ptr() as _,
        ));

        // #94: a pending force-keyframe rides this frame, then clears. Reset
        // before the call so a failed encode does not keep the flag armed for a
        // frame that was never submitted.
        let flags = if self.force_kf {
            VPX_EFLAG_FORCE_KF as _
        } else {
            0
        };
        self.force_kf = false;
        call_vpx!(vpx_codec_encode(
            &mut self.ctx,
            &image,
            pts as _,
            1,         // Duration
            flags,     // Flags
            VPX_DL_REALTIME as _,
        ));

        Ok(EncodeFrames {
            ctx: &mut self.ctx,
            iter: ptr::null(),
        })
    }

    /// Notify the encoder to return any pending packets
    pub fn flush<'a>(&'a mut self) -> Result<EncodeFrames<'a>> {
        call_vpx!(vpx_codec_encode(
            &mut self.ctx,
            ptr::null(),
            -1, // PTS
            1,  // Duration
            0,  // Flags
            VPX_DL_REALTIME as _,
        ));

        Ok(EncodeFrames {
            ctx: &mut self.ctx,
            iter: ptr::null(),
        })
    }

    #[inline]
    pub fn create_video_frame(
        codec_id: VpxVideoCodecId,
        frames: Vec<EncodedVideoFrame>,
    ) -> VideoFrame {
        let mut vf = VideoFrame::new();
        let vpxs = EncodedVideoFrames {
            frames: frames.into(),
            ..Default::default()
        };
        match codec_id {
            VpxVideoCodecId::VP8 => vf.set_vp8s(vpxs),
            VpxVideoCodecId::VP9 => vf.set_vp9s(vpxs),
        }
        vf
    }

    #[inline]
    fn create_frame(frame: &EncodeFrame) -> EncodedVideoFrame {
        EncodedVideoFrame {
            data: Bytes::from(frame.data.to_vec()),
            key: frame.key,
            pts: frame.pts,
            ..Default::default()
        }
    }

    fn bitrate(width: u32, height: u32, ratio: f32) -> u32 {
        let bitrate = base_bitrate(width, height) as f32;
        (bitrate * ratio) as u32
    }

    #[inline]
    fn calc_q_values(ratio: f32) -> (u32, u32) {
        let b = (ratio * 100.0) as u32;
        let b = std::cmp::min(b, 200);
        let q_min1 = 36;
        let q_min2 = 0;
        let q_max1 = 56;
        let q_max2 = 37;

        let t = b as f32 / 200.0;

        let mut q_min: u32 = ((1.0 - t) * q_min1 as f32 + t * q_min2 as f32).round() as u32;
        let mut q_max = ((1.0 - t) * q_max1 as f32 + t * q_max2 as f32).round() as u32;

        q_min = q_min.clamp(q_min2, q_min1);
        q_max = q_max.clamp(q_max2, q_max1);

        (q_min, q_max)
    }

    fn get_yuvfmt(width: u32, height: u32, i444: bool) -> EncodeYuvFormat {
        let mut img = Default::default();
        let fmt = if i444 {
            vpx_img_fmt::VPX_IMG_FMT_I444
        } else {
            vpx_img_fmt::VPX_IMG_FMT_I420
        };
        unsafe {
            vpx_img_wrap(
                &mut img,
                fmt,
                width as _,
                height as _,
                crate::STRIDE_ALIGN as _,
                0x1 as _,
            );
        }
        let pixfmt = if i444 { Pixfmt::I444 } else { Pixfmt::I420 };
        EncodeYuvFormat {
            pixfmt,
            w: img.w as _,
            h: img.h as _,
            stride: img.stride.map(|s| s as usize).to_vec(),
            u: img.planes[1] as usize - img.planes[0] as usize,
            v: img.planes[2] as usize - img.planes[0] as usize,
        }
    }
}

impl Drop for VpxEncoder {
    fn drop(&mut self) {
        unsafe {
            let result = vpx_codec_destroy(&mut self.ctx);
            if result != VPX_CODEC_OK {
                panic!("failed to destroy vpx codec");
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EncodeFrame<'a> {
    /// Compressed data.
    pub data: &'a [u8],
    /// Whether the frame is a keyframe.
    pub key: bool,
    /// Presentation timestamp (in timebase units).
    pub pts: i64,
}

/// #95: the realtime knobs that are **not** the quantizer.
///
/// Everything here was read out of the vendored libvpx 1.15.2 sources rather
/// than assumed, because two of the three "obvious" optimisations turned out
/// not to exist:
///
/// * `g_lag_in_frames` is already **0** in `vp8e_usage_cfg_map`
///   (`vp8/vp8_cx_iface.c:1346`), so "disable lookahead" would have been a
///   no-op edit that looked like work.
/// * VP8's parallelism is **row-parallel** (`vp8cx_create_encoder_threads` in
///   `vp8/encoder/ethreading.c:490`, gated on `oxcf.multi_threaded > 1`, i.e.
///   `g_threads`), not token-partition parallel. Raising
///   `VP8E_SET_TOKEN_PARTITIONS` therefore buys no throughput on this build
///   (`CONFIG_ONTHEFLY_BITPACKING` is off, so those extra partitions would
///   only cost bytes). `g_threads = 4` already yields 3 worker threads and is
///   left alone.
///
/// What is left is real:
///
/// * `rc_buf_sz` / `rc_buf_initial_sz` / `rc_buf_optimal_sz` default to
///   **6000 / 4000 / 5000 ms** (`vp8/vp8_cx_iface.c:1361`). A six-second
///   buffer lets the rate controller bank seconds of budget on a static
///   desktop and then spend it on the next explosion, so the instantaneous
///   bitrate swings far wider than the target. WebRTC's own libvpx adapter
///   uses 1000 ms for exactly this reason.
/// * `g_error_resilient` defaults to 0; the pipeline sets
///   `VPX_ERROR_RESILIENT_DEFAULT`. That makes every frame self-contained,
///   which costs bits on a link where loss is already handled by NACK plus
///   the PLI->`force_keyframe` path.
/// * VP9 has a screen-content mode (`VP9E_SET_TUNE_CONTENT`), i.e. palette and
///   intra-block-copy tooling — the one thing libvpx offers that is *built*
///   for a desktop of flat panels and text.
/// * A keyframe is 100-200 KB at 1080p; unbounded it is a spike the receiver's
///   jitter buffer has to absorb. `VP8E_SET_MAX_INTRA_BITRATE_PCT` caps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpxTuning {
    /// CBR buffer window, milliseconds. Smaller = the controller tracks the
    /// target instead of banking a surplus.
    pub buf_sz_ms: u32,
    /// Where in that window the controller starts.
    pub buf_initial_ms: u32,
    /// Where it tries to sit.
    pub buf_optimal_ms: u32,
    /// Make every frame independently decodable (`VPX_ERROR_RESILIENT_DEFAULT`).
    pub error_resilient: bool,
    /// VP9: enable the screen-content toolset.
    pub screen_content: bool,
    /// Cap a single intra frame at this percentage of the target bitrate.
    /// 0 leaves libvpx's default (unbounded).
    pub max_intra_pct: u32,
    /// VP9: cap a single inter frame, same units. 0 = unbounded.
    pub max_inter_pct: u32,
    /// Override `-cpu-used`. `None` keeps the per-codec value the encoder has
    /// always used (VP8 12, VP9 7).
    pub cpu_used: Option<i32>,
}

impl VpxTuning {
    /// What this pipeline shipped before #95 — kept verbatim so an A/B on the
    /// same binary can reproduce the old numbers instead of trusting a
    /// remembered baseline.
    pub fn legacy() -> Self {
        Self {
            buf_sz_ms: 6000,
            buf_initial_ms: 4000,
            buf_optimal_ms: 5000,
            error_resilient: true,
            screen_content: false,
            max_intra_pct: 0,
            max_inter_pct: 0,
            cpu_used: None,
        }
    }

    /// The realtime defaults (see the type docs for the source of each).
    pub fn tuned() -> Self {
        Self {
            buf_sz_ms: 1000,
            buf_initial_ms: 600,
            buf_optimal_ms: 700,
            error_resilient: false,
            screen_content: true,
            max_intra_pct: 300,
            max_inter_pct: 0,
            cpu_used: None,
        }
    }
}

impl Default for VpxTuning {
    fn default() -> Self {
        Self::tuned()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VpxEncoderConfig {
    /// The width (in pixels).
    pub width: c_uint,
    /// The height (in pixels).
    pub height: c_uint,
    /// The bitrate ratio
    pub quality: f32,
    /// The codec
    pub codec: VpxVideoCodecId,
    /// keyframe interval
    pub keyframe_interval: Option<usize>,
    /// #92: bitrate allocation strategy, fixed for the life of the encoder.
    pub rc: VpxRateControl,
    /// #92: VP8 quantizer index (0..=63, lower is better) used when `rc` is
    /// `Cq`. Ignored under `Cbr`, where `quality` drives the quantizer range.
    pub cq_level: c_uint,
    /// #95: the realtime knobs. `Default` is the tuned set; `VpxTuning::legacy()`
    /// reproduces the pre-#95 encoder exactly.
    pub tuning: VpxTuning,
}

#[derive(Clone, Copy, Debug)]
pub struct VpxDecoderConfig {
    pub codec: VpxVideoCodecId,
}

pub struct EncodeFrames<'a> {
    ctx: &'a mut vpx_codec_ctx_t,
    iter: vpx_codec_iter_t,
}

impl<'a> Iterator for EncodeFrames<'a> {
    type Item = EncodeFrame<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            unsafe {
                let pkt = vpx_codec_get_cx_data(self.ctx, &mut self.iter);
                if pkt.is_null() {
                    return None;
                } else if (*pkt).kind == vpx_codec_cx_pkt_kind::VPX_CODEC_CX_FRAME_PKT {
                    let f = &(*pkt).data.frame;
                    return Some(Self::Item {
                        data: slice::from_raw_parts(f.buf as _, f.sz as _),
                        key: (f.flags & VPX_FRAME_IS_KEY) != 0,
                        pts: f.pts,
                    });
                } else {
                    // Ignore the packet.
                }
            }
        }
    }
}

impl VpxDecoder {
    /// Create a new decoder
    ///
    /// # Errors
    ///
    /// The function may fail if the underlying libvpx does not provide
    /// the VP9 decoder.
    pub fn new(config: VpxDecoderConfig) -> Result<Self> {
        // This is sound because `vpx_codec_ctx` is a repr(C) struct without any field that can
        // cause UB if uninitialized.
        let i = match config.codec {
            VpxVideoCodecId::VP8 => call_vpx_ptr!(vpx_codec_vp8_dx()),
            VpxVideoCodecId::VP9 => call_vpx_ptr!(vpx_codec_vp9_dx()),
        };
        let mut ctx = Default::default();
        let cfg = vpx_codec_dec_cfg_t {
            threads: codec_thread_num(64) as _,
            w: 0,
            h: 0,
        };
        /*
        unsafe {
            println!("{}", vpx_codec_get_caps(i));
        }
        */
        call_vpx!(vpx_codec_dec_init_ver(
            &mut ctx,
            i,
            &cfg,
            0,
            VPX_DECODER_ABI_VERSION as _,
        ));
        Ok(Self { ctx })
    }

    /// Feed some compressed data to the encoder
    ///
    /// The `data` slice is sent to the decoder
    ///
    /// It matches a call to `vpx_codec_decode`.
    pub fn decode<'a>(&'a mut self, data: &[u8]) -> Result<DecodeFrames<'a>> {
        call_vpx!(vpx_codec_decode(
            &mut self.ctx,
            data.as_ptr(),
            data.len() as _,
            ptr::null_mut(),
            0,
        ));

        Ok(DecodeFrames {
            ctx: &mut self.ctx,
            iter: ptr::null(),
        })
    }

    /// Notify the decoder to return any pending frame
    pub fn flush<'a>(&'a mut self) -> Result<DecodeFrames<'a>> {
        call_vpx!(vpx_codec_decode(
            &mut self.ctx,
            ptr::null(),
            0,
            ptr::null_mut(),
            0
        ));
        Ok(DecodeFrames {
            ctx: &mut self.ctx,
            iter: ptr::null(),
        })
    }
}

impl Drop for VpxDecoder {
    fn drop(&mut self) {
        unsafe {
            let result = vpx_codec_destroy(&mut self.ctx);
            if result != VPX_CODEC_OK {
                panic!("failed to destroy vpx codec");
            }
        }
    }
}

pub struct DecodeFrames<'a> {
    ctx: &'a mut vpx_codec_ctx_t,
    iter: vpx_codec_iter_t,
}

impl<'a> Iterator for DecodeFrames<'a> {
    type Item = Image;
    fn next(&mut self) -> Option<Self::Item> {
        let img = unsafe { vpx_codec_get_frame(self.ctx, &mut self.iter) };
        if img.is_null() {
            return None;
        } else {
            return Some(Image(img));
        }
    }
}

// https://chromium.googlesource.com/webm/libvpx/+/bali/vpx/src/vpx_image.c
pub struct Image(*mut vpx_image_t);
impl Image {
    #[inline]
    pub fn new() -> Self {
        Self(std::ptr::null_mut())
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    #[inline]
    pub fn format(&self) -> vpx_img_fmt_t {
        // VPX_IMG_FMT_I420
        self.inner().fmt
    }

    #[inline]
    pub fn inner(&self) -> &vpx_image_t {
        unsafe { &*self.0 }
    }
}

impl GoogleImage for Image {
    #[inline]
    fn width(&self) -> usize {
        self.inner().d_w as _
    }

    #[inline]
    fn height(&self) -> usize {
        self.inner().d_h as _
    }

    #[inline]
    fn stride(&self) -> Vec<i32> {
        self.inner().stride.iter().map(|x| *x as i32).collect()
    }

    #[inline]
    fn planes(&self) -> Vec<*mut u8> {
        self.inner().planes.iter().map(|p| *p as *mut u8).collect()
    }

    fn chroma(&self) -> Chroma {
        match self.inner().fmt {
            vpx_img_fmt::VPX_IMG_FMT_I444 => Chroma::I444,
            _ => Chroma::I420,
        }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { vpx_img_free(self.0) };
        }
    }
}

unsafe impl Send for vpx_codec_ctx_t {}
