//! 解码管线状态机：背压预算、preroll / buffering、EOS flush、输出准备预算。
//!
//! 对应 Chromium 的以下文件（只取可离线验证的状态机与计数规则）：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`DecodePipeline::can_decode_more`] | `media/filters/decoder_stream.cc:340-351` 的 `CanDecodeMore()` |
//! | [`DecodePipeline::can_read_without_stalling`] | `decoder_stream.cc:289-293` |
//! | [`DecodePipeline::prepare_ready_outputs`] / `prepare_budget` | `decoder_stream.h:99-118`、`decoder_stream.cc:1090-1117`（crbug.com/820167：每次只准备固定数量输出） |
//! | [`DecodePipeline::set_skip_prepare_until`] | `decoder_stream.cc:366-370,734-739` 的 `SkipPrepareUntil()` |
//! | [`BufferingState`] / [`UnderflowReason`] | `media/base/buffering_state.h:14-51` |
//! | 输入队列（WP2 `DecoderBufferQueue`） | `media/base/decoder_buffer_queue.{h,cc}` |
//!
//! # 同步拉取模型的边界
//!
//! Chromium 用异步回调表达"解码请求 - 输出回调"，本 crate 的 [`VideoDecoder::decode`]
//! 是同步的：一次调用返回若干帧。因此这里把"pending 请求"记作一个**真实的
//! 计数**（调用期间 +1，返回后 -1），把"输出准备"记作预算化的队列搬运，
//! 而不是异步 `PrepareCB`。状态之间迁移的判定条件与 Chromium 一致，但
//! 不启动线程、不读系统时钟、不碰 GPU。`VideoDecoder` 主要由同包的
//! `decoder.rs` 定义；本模块通过 trait 对象使用它。
//!
//! 时间戳哨兵使用 WP1 的 `crate::timestamp::NO_TIMESTAMP` 限定路径，
//! 不与 WP2 `buffer_queue::NO_TIMESTAMP` / WP3 `frame_pool::ManualClock` 混用。

use std::collections::VecDeque;
use std::fmt;

use crate::buffer::DecoderBuffer;
use crate::buffer_queue::DecoderBufferQueue;
use crate::config::VideoDecoderConfig;
use crate::decoder::{DecoderBudget, VideoDecoder};
use crate::frame::VideoFrame;
use crate::selector::{self, DecodeBudget as FrameBudget};
use crate::status::{DecoderStatus, DecoderStatusCode};
use crate::timestamp;

/// 缓冲状态。对应 `BUFFERING_HAVE_NOTHING` / `BUFFERING_HAVE_ENOUGH`
/// （`buffering_state.h:14-25`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferingState {
    HaveNothing,
    HaveEnough,
}

impl BufferingState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HaveNothing => "BUFFERING_HAVE_NOTHING",
            Self::HaveEnough => "BUFFERING_HAVE_ENOUGH",
        }
    }
}

/// 触发 `HAVE_NOTHING` 的原因（只保留本 crate 能真实判定的两种）。
///
/// 对应 `buffering_state.h:28-51` 的 `DEMUXER_UNDERFLOW` / `DECODER_UNDERFLOW`；
/// `REMOTING_NETWORK_CONGESTION` 属于本仓刻意不迁移的远端渲染边界。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnderflowReason {
    DemuxerUnderflow,
    DecoderUnderflow,
}

impl UnderflowReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DemuxerUnderflow => "DEMUXER_UNDERFLOW",
            Self::DecoderUnderflow => "DECODER_UNDERFLOW",
        }
    }
}

/// 管线阶段。对应 `DecoderStream::State`（`decoder_stream.h:157-166`），
/// 去掉本 crate 不涉及的 `Uninitialized` / `kStateInitializing` 之外的异步细节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelinePhase {
    Normal,
    /// 已收到 EOS，正在把解码器里剩下的帧吐出来。
    Flushing,
    /// 配置变更 / fallback：解码器正在重新初始化（背压名额按 0 处理）。
    Reinitializing,
    /// EOS 已完成，后续读取都只能拿到 EOS。
    EndOfStream,
    /// 解码错误；`Reset()` 不会把它自愈（`decoder_stream.h:89-90`）。
    Error,
}

/// 送入 [`DecodePipeline::enqueue`] 的失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueError {
    /// 管线处于错误状态，不再接受新缓冲。
    PipelineInError,
    /// 已经缓存过一个 EOS 缓冲。
    AlreadyEndOfStream,
}

impl fmt::Display for EnqueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PipelineInError => f.write_str("pipeline is in error state"),
            Self::AlreadyEndOfStream => f.write_str("end-of-stream buffer already enqueued"),
        }
    }
}

impl std::error::Error for EnqueueError {}

/// 一次 [`DecodePipeline::decode_some`] 的真实进度（不是写死指标）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeProgress {
    pub buffers_decoded: usize,
    pub frames_produced: usize,
    pub frames_prepared: usize,
    pub reached_end_of_stream: bool,
}

/// 同步解码管线。
///
/// 所有状态都在这里；解码器由调用方以 `&mut dyn VideoDecoder` 传入，
/// 管线**不分配、不拥有**解码器。这样 seek / fallback 时"重用同一个实例"
/// 还是"换一个新实例"由调用方决定，而 WP2 的 `DecoderSelector::resume`
/// 正好负责后者。
#[derive(Debug)]
pub struct DecodePipeline {
    input: DecoderBufferQueue,
    budget: DecoderBudget,
    ready: VecDeque<VideoFrame>,
    unprepared: VecDeque<VideoFrame>,
    pending: usize,
    /// 已经收到但还没送进解码器的 EOS 缓冲。
    eos: Option<DecoderBuffer>,
    eos_sent: bool,
    phase: PipelinePhase,
    buffering: BufferingState,
    underflow: Option<UnderflowReason>,
    error: Option<DecoderStatus>,
    /// preroll 目标：ready 帧数达到它才算 `HAVE_ENOUGH`。
    preroll_target: usize,
    /// 每轮最多准备多少个输出（对应 `PrepareCB` 的固定批量）。
    prepare_budget: usize,
    /// 对应 `skip_prepare_until_timestamp_`：默认 `NO_TIMESTAMP` 表示不跳过。
    skip_prepare_until_timestamp: i64,
}

impl Default for DecodePipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodePipeline {
    pub fn new() -> Self {
        Self {
            input: DecoderBufferQueue::new(),
            // 与 trait 默认值一致；第一次 `decode_some` / `initialize` 会覆盖。
            budget: DecoderBudget::from_parts(1, true, false),
            ready: VecDeque::new(),
            unprepared: VecDeque::new(),
            pending: 0,
            eos: None,
            eos_sent: false,
            phase: PipelinePhase::Normal,
            buffering: BufferingState::HaveNothing,
            underflow: None,
            error: None,
            preroll_target: 1,
            prepare_budget: 1,
            skip_prepare_until_timestamp: timestamp::NO_TIMESTAMP,
        }
    }

    /// 设置 preroll 深度；0 表示"任何时刻都算有足够输出"。
    pub fn with_preroll(mut self, frames: usize) -> Self {
        self.preroll_target = frames;
        self
    }

    /// 设置每轮输出准备预算；0 表示**不准备**（unprepared 会一直堆积）。
    pub fn with_prepare_budget(mut self, budget: usize) -> Self {
        self.prepare_budget = budget;
        self
    }

    pub const fn preroll_target(&self) -> usize {
        self.preroll_target
    }

    pub const fn prepare_budget(&self) -> usize {
        self.prepare_budget
    }

    pub const fn skip_prepare_until_timestamp(&self) -> i64 {
        self.skip_prepare_until_timestamp
    }

    /// 对应 `SkipPrepareUntil(start_timestamp)`：输出若 `timestamp + average_duration`
    /// 早于该值，就跳过昂贵准备直接进 ready（`decoder_stream.cc:734-739`）。
    pub fn set_skip_prepare_until(&mut self, timestamp: i64) {
        self.skip_prepare_until_timestamp = timestamp;
    }

    // —— 解码器生命周期（重用 / 复位 / 错误恢复）——

    /// 用配置初始化解码器并重置管线。
    ///
    /// 失败时进入 [`PipelinePhase::Error`] 并保留原始状态；调用方可用 WP2
    /// `DecoderSelector::resume` 选新解码器后再调用 [`Self::recover`]。
    pub fn initialize(
        &mut self,
        decoder: &mut dyn VideoDecoder,
        config: &VideoDecoderConfig,
        low_delay: bool,
    ) -> DecoderStatus {
        // 初始化的是一台新/已复位的解码器：清管线状态但不额外 `decoder.reset()`。
        self.clear_runtime_state();
        let status = decoder.initialize(config, low_delay);
        self.budget = DecoderBudget::observe(decoder);
        if status.is_ok() {
            self.error = None;
            self.phase = PipelinePhase::Normal;
            self.buffering = BufferingState::HaveNothing;
            self.underflow = None;
        } else {
            self.fail(status.clone());
        }
        status
    }

    /// 复位：**解码器实例被复用**，管线状态被清空。
    ///
    /// 对应 `DecoderStream::Reset()`（`decoder_stream.cc:238-261`）：清输出、
    /// 调 `decoder.reset()`；若之前已进入错误态，`Reset()` 不会把它变成
    /// Normal（`decoder_stream.h:89-90`），这正是"复位不等于恢复"的约定。
    pub fn reset(&mut self, decoder: &mut dyn VideoDecoder) {
        decoder.reset();
        self.clear_runtime_state();
        self.budget = DecoderBudget::observe(decoder);
        if self.phase != PipelinePhase::Error {
            self.phase = PipelinePhase::Normal;
        }
    }

    /// 错误恢复：先按状态码决定是否复位，再用同一实例（或调用方换入的新实例）
    /// 重新初始化。成功才回到 Normal；失败继续保留**第一个**错误原因。
    ///
    /// Chromium 的做法是 fallback 到**新的**解码器（`ResumeDecoderSelection`），
    /// 本模块不分配解码器，所以把"换实例"留给调用方；这里只做
    /// `reset + initialize` 的握手，状态迁移语义一致。
    pub fn recover(
        &mut self,
        decoder: &mut dyn VideoDecoder,
        config: &VideoDecoderConfig,
        low_delay: bool,
    ) -> Result<(), DecoderStatus> {
        if self.phase != PipelinePhase::Error {
            return Ok(());
        }
        if self
            .error
            .as_ref()
            .is_some_and(DecoderStatus::requires_reset)
        {
            decoder.reset();
        }
        self.phase = PipelinePhase::Reinitializing;
        let status = decoder.initialize(config, low_delay);
        self.budget = DecoderBudget::observe(decoder);
        if status.is_ok() {
            self.clear_runtime_state();
            self.error = None;
            self.phase = PipelinePhase::Normal;
            Ok(())
        } else {
            self.fail(status.clone());
            Err(status)
        }
    }

    /// 进入错误态：清掉所有已解码输出与在途请求，保留根因。
    fn fail(&mut self, status: DecoderStatus) {
        self.error = Some(status);
        self.phase = PipelinePhase::Error;
        self.ready.clear();
        self.unprepared.clear();
        self.pending = 0;
        self.buffering = BufferingState::HaveNothing;
        self.underflow = None;
    }

    /// 清空运行时状态（保留 `phase` / `error` 由调用方决定如何处理）。
    fn clear_runtime_state(&mut self) {
        self.input.clear();
        self.eos = None;
        self.eos_sent = false;
        self.ready.clear();
        self.unprepared.clear();
        self.pending = 0;
        self.buffering = BufferingState::HaveNothing;
        self.underflow = None;
    }

    // —— 输入与背压 ——

    /// 追加一个待解码缓冲。EOS 不进 WP2 队列（其 `push()` 会拒绝），
    /// 而是单独缓存，等普通缓冲全部解码后再送给解码器。
    pub fn enqueue(&mut self, buffer: DecoderBuffer) -> Result<(), EnqueueError> {
        if self.phase == PipelinePhase::Error {
            return Err(EnqueueError::PipelineInError);
        }
        if self.eos.is_some() || self.eos_sent {
            return Err(EnqueueError::AlreadyEndOfStream);
        }
        if buffer.is_end_of_stream() {
            self.eos = Some(buffer);
        } else {
            // WP2 `DecoderBufferQueue::push()` 只拒绝 EOS，普通缓冲不会失败。
            let _ = self.input.push(buffer);
        }
        Ok(())
    }

    /// 是否还有缓冲或待送的 EOS（Chromium 的 `buffers_left`）。
    pub fn buffers_left(&self) -> bool {
        !self.input.is_empty() || self.eos.is_some()
    }

    /// 三个计数的一份 WP2 快照：`ready + unprepared + pending`。
    pub fn decode_budget(&self) -> FrameBudget {
        FrameBudget {
            ready: self.ready.len(),
            unprepared: self.unprepared.len(),
            pending: self.pending,
        }
    }

    fn phase_allows_decoding(&self) -> bool {
        !matches!(
            self.phase,
            PipelinePhase::Reinitializing | PipelinePhase::EndOfStream | PipelinePhase::Error
        )
    }

    /// 用缓存的预算快照回答 `CanDecodeMore()`。
    pub fn can_decode_more(&self) -> bool {
        self.phase_allows_decoding()
            && self.buffers_left()
            && self.budget.has_room_for(self.decode_budget().total())
    }

    /// 用真实解码器回答 `CanDecodeMore()`（WP2 的纯函数入口）。
    pub fn can_decode_more_with(&self, decoder: &dyn VideoDecoder) -> bool {
        self.phase_allows_decoding()
            && selector::can_decode_more(decoder, self.buffers_left(), self.decode_budget())
    }

    /// 组合判定：已有输出或解码器不阻塞时，读取不会 stall。
    pub fn can_read_without_stalling(&self) -> bool {
        self.budget
            .can_read_without_stalling(self.ready.len(), self.unprepared.len())
    }

    /// 用真实解码器做 `CanReadWithoutStalling()` 组合判定（WP2 纯函数入口）。
    pub fn can_read_without_stalling_with(&self, decoder: &dyn VideoDecoder) -> bool {
        selector::can_read_without_stalling(decoder, self.ready.len(), self.unprepared.len())
    }

    // —— 解码与输出准备 ——

    /// 在预算允许范围内尽量送缓冲给解码器，返回本轮真实进度。
    ///
    /// 每轮刷新一次 [`DecoderBudget`] 快照；EOS 只在输入队列空之后送出。
    /// 解码错误返回 `Err`，管线已进入错误态，输出已清空。
    pub fn decode_some(
        &mut self,
        decoder: &mut dyn VideoDecoder,
    ) -> Result<DecodeProgress, DecoderStatus> {
        self.budget = DecoderBudget::observe(decoder);
        let mut progress = DecodeProgress::default();
        if !self.phase_allows_decoding() {
            self.update_buffering_state();
            return Ok(progress);
        }

        // 最多 max_requests 个普通请求 + 1 个 EOS；缓冲数本身也提供上界。
        let max_iterations = self.budget.max_decode_requests().saturating_add(1);
        for _ in 0..max_iterations {
            if !self.can_decode_more_with(decoder) {
                break;
            }
            let (buffer, is_eos) = match self.input.pop() {
                Some(buffer) => (buffer, false),
                None => match self.eos.take() {
                    Some(buffer) => {
                        self.eos_sent = true;
                        self.phase = PipelinePhase::Flushing;
                        (buffer, true)
                    }
                    None => break,
                },
            };

            self.pending += 1;
            progress.buffers_decoded += 1;
            match decoder.decode(&buffer) {
                Ok(frames) => {
                    self.pending = self.pending.saturating_sub(1);
                    for frame in frames {
                        self.route_output(frame, &mut progress);
                    }
                    progress.frames_prepared += self.prepare_ready_outputs(self.prepare_budget);
                    if is_eos {
                        progress.reached_end_of_stream = true;
                        self.phase = PipelinePhase::EndOfStream;
                        // 同步模型里"flush 完成"就是已经攒够了可交付输出。
                        self.mark_have_enough();
                        break;
                    }
                    self.update_buffering_state();
                }
                Err(status) => {
                    self.pending = self.pending.saturating_sub(1);
                    if status.code() == DecoderStatusCode::Aborted {
                        // 复位期间返回的 kAborted 不算错误（decoder_stream.cc:625-628）。
                        self.update_buffering_state();
                        return Ok(progress);
                    }
                    self.fail(status.clone());
                    return Err(status);
                }
            }
        }
        self.update_buffering_state();
        Ok(progress)
    }

    /// 把一帧放到 unprepared 或 ready；对应 `OnDecodeOutputReady()` 的分支。
    fn route_output(&mut self, frame: VideoFrame, progress: &mut DecodeProgress) {
        progress.frames_produced += 1;
        let output_end = frame.timestamp().saturating_add(self.average_duration());
        if output_end < self.skip_prepare_until_timestamp {
            // 跳过昂贵准备时 Chromium 直接把它压进 ready_outputs_。
            self.ready.push_back(frame);
        } else {
            self.unprepared.push_back(frame);
        }
    }

    /// 由 WP2 队列的 in-order 时间戳推断平均帧时长；不足两帧时为 0。
    pub fn average_duration(&self) -> i64 {
        let in_order = self.input.in_order_len();
        if in_order < 2 {
            return 0;
        }
        self.input.duration() / (in_order as i64 - 1)
    }

    /// 把 unprepared 输出搬到 ready，最多 `limit` 个且不超过 `max_ready_outputs`。
    ///
    /// 对齐 `MaybePrepareAnotherOutput()`（`decoder_stream.cc:1090-1117`）：
    /// ready 已满时**不**开始新的准备，这正是"限制 burst 输出资源占用"的核心。
    pub fn prepare_ready_outputs(&mut self, limit: usize) -> usize {
        let capacity = self
            .budget
            .max_ready_outputs()
            .saturating_sub(self.ready.len());
        let count = limit.min(capacity).min(self.unprepared.len());
        for _ in 0..count {
            let frame = self.unprepared.pop_front().expect("count <= len");
            self.ready.push_back(frame);
        }
        count
    }

    /// 取走一帧已就绪输出；取走后立刻重算 buffering 状态。
    pub fn take_ready_frame(&mut self) -> Option<VideoFrame> {
        let frame = self.ready.pop_front();
        if frame.is_some() {
            self.update_buffering_state();
        }
        frame
    }

    /// 取走全部就绪输出（EOS flush 后批量交付用）。
    pub fn take_all_ready_frames(&mut self) -> Vec<VideoFrame> {
        let frames: Vec<_> = self.ready.drain(..).collect();
        if !frames.is_empty() {
            self.update_buffering_state();
        }
        frames
    }

    // —— buffering 状态机 ——

    pub const fn buffering_state(&self) -> BufferingState {
        self.buffering
    }

    pub const fn underflow_reason(&self) -> Option<UnderflowReason> {
        self.underflow
    }

    pub const fn phase(&self) -> PipelinePhase {
        self.phase
    }

    pub fn error(&self) -> Option<&DecoderStatus> {
        self.error.as_ref()
    }

    pub fn mark_have_enough(&mut self) {
        self.buffering = BufferingState::HaveEnough;
        self.underflow = None;
    }

    pub fn note_demuxer_underflow(&mut self) {
        self.buffering = BufferingState::HaveNothing;
        self.underflow = Some(UnderflowReason::DemuxerUnderflow);
    }

    pub fn note_decoder_underflow(&mut self) {
        self.buffering = BufferingState::HaveNothing;
        self.underflow = Some(UnderflowReason::DecoderUnderflow);
    }

    /// 由真实队列 / 输出状态推导 buffering。判定顺序：
    /// 1. flush 完成（EOS 已送、无在途/未准备输出）→ HAVE_ENOUGH；
    /// 2. ready 达到 preroll 目标 → HAVE_ENOUGH；
    /// 3. 正在 flush / EOS / 有在途请求或未准备输出 → DECODER_UNDERFLOW；
    /// 4. 输入队列与 EOS 都空 → DEMUXER_UNDERFLOW；
    /// 5. 其余等待输入的情况 → HAVE_NOTHING 且无具体原因。
    pub fn update_buffering_state(&mut self) {
        if self.phase == PipelinePhase::Error {
            self.buffering = BufferingState::HaveNothing;
            self.underflow = None;
            return;
        }
        if self.phase == PipelinePhase::EndOfStream
            && self.pending == 0
            && self.unprepared.is_empty()
            && self.input.is_empty()
            && !self.eos.is_some()
        {
            self.mark_have_enough();
            return;
        }
        if self.ready.len() >= self.preroll_target {
            self.mark_have_enough();
            return;
        }
        if self.phase == PipelinePhase::Flushing
            || self.phase == PipelinePhase::EndOfStream
            || self.eos_sent
            || self.eos.is_some()
            || self.pending > 0
            || !self.unprepared.is_empty()
        {
            self.note_decoder_underflow();
            return;
        }
        if self.input.is_empty() {
            self.note_demuxer_underflow();
            return;
        }
        self.buffering = BufferingState::HaveNothing;
        self.underflow = None;
    }

    // —— 只读观测 ——

    pub fn ready_len(&self) -> usize {
        self.ready.len()
    }

    pub fn unprepared_len(&self) -> usize {
        self.unprepared.len()
    }

    pub fn pending(&self) -> usize {
        self.pending
    }

    pub fn input_len(&self) -> usize {
        self.input.len()
    }

    pub fn input_memory_usage(&self) -> usize {
        self.input.memory_usage_in_bytes()
    }

    pub const fn budget(&self) -> &DecoderBudget {
        &self.budget
    }

    pub fn is_flushing(&self) -> bool {
        self.phase == PipelinePhase::Flushing || self.eos_sent
    }

    pub fn reached_end_of_stream(&self) -> bool {
        matches!(self.phase, PipelinePhase::EndOfStream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VideoCodec;
    use crate::codec::VideoCodecProfile;
    use crate::config::{level_8bit_420, AlphaMode, VideoTransformation};
    use crate::decoder::VideoDecoderType;
    use crate::frame::VideoPixelFormat;
    use crate::geometry::{Rect, Size};

    /// 可编排的假解码器：每次 `decode()` 返回指定帧数，可注入错误。
    struct StubDecoder {
        max_requests: usize,
        can_read: bool,
        frames_per_decode: usize,
        error: Option<DecoderStatusCode>,
        decode_calls: usize,
        reset_calls: usize,
        init_calls: usize,
    }

    impl StubDecoder {
        fn new(max_requests: usize, frames_per_decode: usize) -> Self {
            Self {
                max_requests,
                can_read: true,
                frames_per_decode,
                error: None,
                decode_calls: 0,
                reset_calls: 0,
                init_calls: 0,
            }
        }

        fn failing(code: DecoderStatusCode) -> Self {
            Self {
                error: Some(code),
                ..Self::new(1, 0)
            }
        }

        fn cannot_read(mut self) -> Self {
            self.can_read = false;
            self
        }
    }

    impl VideoDecoder for StubDecoder {
        fn initialize(&mut self, _config: &VideoDecoderConfig, _low_delay: bool) -> DecoderStatus {
            self.init_calls += 1;
            DecoderStatus::default()
        }

        fn decode(&mut self, buffer: &DecoderBuffer) -> Result<Vec<VideoFrame>, DecoderStatus> {
            self.decode_calls += 1;
            if let Some(code) = self.error {
                return Err(DecoderStatus::new(code));
            }
            let base = buffer.timestamp();
            let mut frames = Vec::new();
            for index in 0..self.frames_per_decode {
                frames.push(
                    VideoFrame::from_native(
                        VideoPixelFormat::NV12,
                        Size::new(16, 16),
                        Rect::new(0, 0, 16, 16),
                        Size::new(16, 16),
                        vec![0, 0],
                        base + index as i64,
                        1,
                    )
                    .expect("valid stub frame"),
                );
            }
            Ok(frames)
        }

        fn reset(&mut self) {
            self.reset_calls += 1;
        }

        fn can_read_without_stalling(&self) -> bool {
            self.can_read
        }

        fn max_decode_requests(&self) -> usize {
            self.max_requests
        }

        fn decoder_type(&self) -> VideoDecoderType {
            VideoDecoderType::Software
        }
    }

    fn config() -> VideoDecoderConfig {
        VideoDecoderConfig::new(
            VideoCodec::H264,
            VideoCodecProfile::H264Baseline,
            level_8bit_420(),
            AlphaMode::IsOpaque,
            crate::config::bt709_color_space(),
            VideoTransformation::None,
            Size::new(16, 16),
            Rect::new(0, 0, 16, 16),
            Size::new(16, 16),
            Vec::new(),
        )
    }

    /// 绕过实际解码，直接把计数写进管线，以穷举背压真值表。
    fn pipeline_with_counts(ready: usize, unprepared: usize, pending: usize) -> DecodePipeline {
        let mut pipeline = DecodePipeline::new();
        pipeline.ready.extend((0..ready).map(|_| {
            VideoFrame::from_native(
                VideoPixelFormat::NV12,
                Size::new(16, 16),
                Rect::new(0, 0, 16, 16),
                Size::new(16, 16),
                vec![0, 0],
                0,
                0,
            )
            .expect("valid stub frame")
        }));
        pipeline.unprepared.extend((0..unprepared).map(|_| {
            VideoFrame::from_native(
                VideoPixelFormat::NV12,
                Size::new(16, 16),
                Rect::new(0, 0, 16, 16),
                Size::new(16, 16),
                vec![0, 0],
                0,
                0,
            )
            .expect("valid stub frame")
        }));
        pipeline.pending = pending;
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 0))
            .expect("input");
        pipeline
    }

    #[test]
    fn can_decode_more_uses_three_count_truth_table() {
        // max_requests = 4，三种计数之和严格小于 4 才允许新请求。
        let truth = [
            (0, 0, 0, true),
            (1, 1, 1, true),
            (2, 1, 1, false),
            (0, 0, 4, false),
            (0, 4, 0, false),
            (4, 0, 0, false),
        ];
        let decoder = StubDecoder::new(4, 0);
        for (ready, unprepared, pending, expected) in truth {
            let mut pipeline = pipeline_with_counts(ready, unprepared, pending);
            pipeline.budget = DecoderBudget::observe(&decoder);
            assert_eq!(
                pipeline.can_decode_more_with(&decoder),
                expected,
                "ready={ready} unprepared={unprepared} pending={pending}"
            );
            assert_eq!(pipeline.can_decode_more(), expected);
        }
        let pipeline = pipeline_with_counts(0, 0, 0);
        assert!(pipeline.buffers_left());
    }

    #[test]
    fn ready_output_cap_stops_taking_decode_requests() {
        let mut pipeline = DecodePipeline::new().with_prepare_budget(4);
        let mut decoder = StubDecoder::new(4, 3);
        for index in 0..4 {
            pipeline
                .enqueue(DecoderBuffer::new(vec![1], index * 10, 10))
                .expect("input");
        }
        let progress = pipeline.decode_some(&mut decoder).expect("decode");
        // 每帧都占背压名额：ready 上限 4、每次解码 3 帧，所以只容得下 2 次解码。
        assert_eq!(progress.buffers_decoded, 2);
        assert_eq!(progress.frames_produced, 6);
        // max_ready_outputs == 4，超出部分只能留在 unprepared。
        assert_eq!(pipeline.ready_len(), 4);
        assert_eq!(pipeline.unprepared_len(), 2);
        assert!(!pipeline.can_decode_more());
        assert_eq!(pipeline.prepare_ready_outputs(8), 0);
        assert_eq!(pipeline.unprepared_len(), 2);
    }

    #[test]
    fn eos_flush_emits_all_frames_and_reaches_have_enough() {
        let mut pipeline = DecodePipeline::new().with_prepare_budget(8);
        let mut decoder = StubDecoder::new(2, 2);
        for index in 0..4 {
            pipeline
                .enqueue(DecoderBuffer::new(vec![1], index * 10, 10))
                .expect("input");
        }
        pipeline
            .enqueue(DecoderBuffer::end_of_stream(40))
            .expect("eos");
        let mut decoded = 0;
        let mut frames = Vec::new();
        for _ in 0..10 {
            let progress = pipeline.decode_some(&mut decoder).expect("decode");
            decoded += progress.buffers_decoded;
            frames.extend(pipeline.take_all_ready_frames());
            if progress.reached_end_of_stream {
                break;
            }
        }
        assert_eq!(decoded, 5, "four buffers plus EOS");
        assert!(pipeline.reached_end_of_stream());
        assert!(!pipeline.buffers_left());
        assert_eq!(frames.len(), 10);
        assert_eq!(
            frames.iter().map(VideoFrame::timestamp).collect::<Vec<_>>(),
            vec![0, 1, 10, 11, 20, 21, 30, 31, 40, 41]
        );
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveEnough);
        assert_eq!(pipeline.underflow_reason(), None);
    }

    #[test]
    fn demuxer_underflow_sets_have_nothing() {
        let mut pipeline = DecodePipeline::new();
        pipeline.update_buffering_state();
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveNothing);
        assert_eq!(
            pipeline.underflow_reason(),
            Some(UnderflowReason::DemuxerUnderflow)
        );
        assert_eq!(
            pipeline.buffering_state().as_str(),
            "BUFFERING_HAVE_NOTHING"
        );
        assert_eq!(
            UnderflowReason::DemuxerUnderflow.as_str(),
            "DEMUXER_UNDERFLOW"
        );
    }

    #[test]
    fn decoder_underflow_sets_have_nothing() {
        let mut pipeline = DecodePipeline::new().with_preroll(4);
        pipeline
            .enqueue(DecoderBuffer::end_of_stream(0))
            .expect("eos");
        pipeline.update_buffering_state();
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveNothing);
        assert_eq!(
            pipeline.underflow_reason(),
            Some(UnderflowReason::DecoderUnderflow)
        );
        assert_eq!(
            UnderflowReason::DecoderUnderflow.as_str(),
            "DECODER_UNDERFLOW"
        );

        pipeline.note_demuxer_underflow();
        assert_eq!(
            pipeline.underflow_reason(),
            Some(UnderflowReason::DemuxerUnderflow)
        );
        pipeline.mark_have_enough();
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveEnough);
        assert_eq!(pipeline.underflow_reason(), None);
    }

    #[test]
    fn preroll_target_gates_have_enough() {
        let mut pipeline = DecodePipeline::new().with_preroll(2).with_prepare_budget(2);
        let mut decoder = StubDecoder::new(1, 1);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 10))
            .expect("input");
        pipeline.decode_some(&mut decoder).expect("decode");
        assert_eq!(pipeline.ready_len(), 1);
        assert_eq!(pipeline.unprepared_len(), 0);
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveNothing);
        assert_eq!(
            pipeline.underflow_reason(),
            Some(UnderflowReason::DemuxerUnderflow)
        );
        assert_eq!(pipeline.take_ready_frame().map(|f| f.timestamp()), Some(0));
    }

    #[test]
    fn skip_prepare_until_routes_outputs_directly_to_ready() {
        let mut pipeline = DecodePipeline::new();
        pipeline.set_skip_prepare_until(1_000);
        assert_eq!(pipeline.skip_prepare_until_timestamp(), 1_000);
        let mut decoder = StubDecoder::new(1, 1);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 10, 10))
            .expect("input");
        let progress = pipeline.decode_some(&mut decoder).expect("decode");
        assert_eq!(progress.frames_produced, 1);
        assert_eq!(progress.frames_prepared, 0);
        assert_eq!(pipeline.unprepared_len(), 0);
        assert_eq!(pipeline.ready_len(), 1);
    }

    #[test]
    fn prepare_budget_limits_outputs_per_pump() {
        let mut pipeline = DecodePipeline::new().with_prepare_budget(1);
        let mut decoder = StubDecoder::new(1, 3);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 10))
            .expect("input");
        let progress = pipeline.decode_some(&mut decoder).expect("decode");
        assert_eq!(progress.frames_produced, 3);
        assert_eq!(progress.frames_prepared, 1);
        assert_eq!(pipeline.ready_len(), 1);
        assert_eq!(pipeline.unprepared_len(), 2);
        assert_eq!(pipeline.prepare_ready_outputs(1), 0, "ready cap is 1");
    }

    #[test]
    fn reset_clears_state_but_reuses_the_decoder_instance() {
        let mut pipeline = DecodePipeline::new().with_prepare_budget(4);
        let mut decoder = StubDecoder::new(2, 1);
        assert!(pipeline.initialize(&mut decoder, &config(), false).is_ok());
        pipeline
            .enqueue(DecoderBuffer::new(vec![1, 2, 3], 0, 0))
            .expect("input");
        pipeline.decode_some(&mut decoder).expect("decode");
        pipeline
            .enqueue(DecoderBuffer::end_of_stream(10))
            .expect("eos");
        assert!(pipeline.buffers_left());

        pipeline.reset(&mut decoder);
        assert_eq!(decoder.reset_calls, 1);
        assert_eq!(decoder.init_calls, 1, "reset must not reinitialize");
        assert_eq!(pipeline.input_len(), 0);
        assert_eq!(pipeline.input_memory_usage(), 0);
        assert_eq!(pipeline.ready_len(), 0);
        assert_eq!(pipeline.unprepared_len(), 0);
        assert_eq!(pipeline.pending(), 0);
        assert!(!pipeline.buffers_left());
        assert!(!pipeline.reached_end_of_stream());
        assert_eq!(pipeline.phase(), PipelinePhase::Normal);
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveNothing);
    }

    #[test]
    fn decode_error_enters_error_state_and_clears_outputs() {
        let mut pipeline = DecodePipeline::new();
        let mut decoder = StubDecoder::failing(DecoderStatusCode::MalformedBitstream);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 0))
            .expect("input");
        let status = pipeline
            .decode_some(&mut decoder)
            .expect_err("decode must fail");
        assert_eq!(status.code(), DecoderStatusCode::MalformedBitstream);
        assert_eq!(pipeline.phase(), PipelinePhase::Error);
        assert_eq!(
            pipeline.error().map(DecoderStatus::code),
            Some(status.code())
        );
        assert_eq!(pipeline.pending(), 0);
        assert_eq!(pipeline.ready_len(), 0);
        assert_eq!(pipeline.buffering_state(), BufferingState::HaveNothing);
        assert_eq!(
            pipeline.enqueue(DecoderBuffer::new(vec![2], 10, 0)),
            Err(EnqueueError::PipelineInError)
        );
        // 错误态下 `Reset()` 不自愈；下一次初始化才清空错误。
        pipeline.reset(&mut decoder);
        assert_eq!(pipeline.phase(), PipelinePhase::Error);
    }

    #[test]
    fn recovery_reinitializes_same_decoder_instance_and_keeps_first_error() {
        let mut pipeline = DecodePipeline::new();
        let mut decoder = StubDecoder::failing(DecoderStatusCode::MalformedBitstream);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 0))
            .expect("input");
        let _ = pipeline.decode_some(&mut decoder).expect_err("first error");

        decoder.error = None;
        pipeline
            .recover(&mut decoder, &config(), false)
            .expect("recovered");
        assert_eq!(pipeline.phase(), PipelinePhase::Normal);
        assert_eq!(pipeline.error(), None);
        assert_eq!(
            decoder.reset_calls, 1,
            "requires_reset() must trigger reset"
        );
        assert_eq!(decoder.init_calls, 1);
        assert_eq!(pipeline.input_len(), 0);

        // 非错误态恢复是空操作。
        pipeline
            .recover(&mut decoder, &config(), false)
            .expect("no-op");
        assert_eq!(decoder.init_calls, 1);
    }

    #[test]
    fn can_read_without_stalling_uses_cached_snapshot_when_no_outputs() {
        let mut pipeline = DecodePipeline::new();
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 0))
            .expect("input");
        let decoder = StubDecoder::new(1, 0).cannot_read();
        pipeline.budget = DecoderBudget::observe(&decoder);
        assert!(!pipeline.can_read_without_stalling());
        assert!(!pipeline.can_read_without_stalling_with(&decoder));
    }

    #[test]
    fn aborted_decode_is_not_an_error() {
        let mut pipeline = DecodePipeline::new();
        let mut decoder = StubDecoder::failing(DecoderStatusCode::Aborted);
        pipeline
            .enqueue(DecoderBuffer::new(vec![1], 0, 0))
            .expect("input");
        let progress = pipeline.decode_some(&mut decoder).expect("aborted is ok");
        assert_eq!(progress.buffers_decoded, 1);
        assert_eq!(pipeline.phase(), PipelinePhase::Normal);
        assert_eq!(pipeline.error(), None);
    }

    #[test]
    fn duplicate_end_of_stream_is_rejected() {
        let mut pipeline = DecodePipeline::new();
        pipeline
            .enqueue(DecoderBuffer::end_of_stream(0))
            .expect("first eos");
        assert_eq!(
            pipeline.enqueue(DecoderBuffer::end_of_stream(1)),
            Err(EnqueueError::AlreadyEndOfStream)
        );
        assert_eq!(
            EnqueueError::PipelineInError.to_string(),
            "pipeline is in error state"
        );
    }

    #[test]
    fn average_duration_comes_from_wp2_in_order_queue() {
        let mut pipeline = DecodePipeline::new();
        assert_eq!(pipeline.average_duration(), 0);
        for (index, timestamp) in [0, 10, 20].into_iter().enumerate() {
            pipeline
                .enqueue(DecoderBuffer::new(vec![1], timestamp, 999))
                .expect("input");
            assert_eq!(pipeline.input_len(), index + 1);
        }
        assert_eq!(pipeline.average_duration(), 10);
    }
}
