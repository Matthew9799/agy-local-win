//! Thinking-stream repetition-trap detector (v5.2.1 parity).

use std::time::{Duration, Instant};

use super::sanitize::floor_char_boundary;

pub const LOOP_DETECTION_WINDOW: usize = 500;
pub const LOOP_DETECTION_MIN_CYCLE: usize = 3;
pub const LOOP_DETECTION_MAX_CYCLE: usize = 200;
pub const LOOP_DETECTION_THRESHOLD: f64 = 0.75;
/// Cooldown between repeat alerts for the SAME ongoing loop episode.
pub const LOOP_DETECTION_COOLDOWN_SECS: f64 = 20.0;
/// System notice appended to the NEXT LLM request when thinking was detected
/// looping mid-turn (hidden restart — never rendered in the UI).
pub const LOOP_RESTART_NOTICE: &str = "[LOOP-RECOVERY NOTICE] Your previous response detected that your thinking output had entered a repetition loop (the same phrase/cycle repeated many times within the last few hundred characters). Do NOT resume that line of thought: restate the current task state in one or two fresh sentences, then proceed directly with a concrete next step (a tool call or a concise answer). Never repeat text you already produced.";

/// Result of a confident repetition scan over the rolling thinking window.
#[derive(Debug, Clone)]
pub struct LoopScanInfo {
    pub cycle: usize,
    pub repeats: usize,
    pub coverage: f64,
    pub phases: usize,
    pub confidence: f64,
    pub sample: String,
}

pub struct ThinkingLoopDetector {
    window: usize,
    threshold: f64,
    cooldown: Duration,
    min_cycle: usize,
    max_cycle: usize,
    buf: String,
    last_report: Option<Instant>,
    episodes: u32,
}

impl ThinkingLoopDetector {
    pub fn new() -> Self {
        Self {
            window: LOOP_DETECTION_WINDOW,
            threshold: LOOP_DETECTION_THRESHOLD,
            cooldown: Duration::from_secs_f64(LOOP_DETECTION_COOLDOWN_SECS),
            min_cycle: LOOP_DETECTION_MIN_CYCLE,
            max_cycle: LOOP_DETECTION_MAX_CYCLE,
            buf: String::new(),
            last_report: None,
            episodes: 0,
        }
    }

    pub fn feed(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.buf.push_str(delta);
        if self.buf.len() > self.window {
            let cut = self.buf.len() - self.window;
            let cut = floor_char_boundary(&self.buf, cut);
            self.buf.drain(..cut);
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.last_report = None;
        self.episodes = 0;
    }

    pub fn scan(&mut self) -> Option<LoopScanInfo> {
        let text = self.buf.as_str();
        let n = text.len();
        let max_p = self.max_cycle.min(n / 3);
        if n < 120 || n < self.min_cycle * 3 || max_p < self.min_cycle {
            return None;
        }
        let mut distinct_chars = [0u8; 2];
        let mut distinct_n = 0usize;
        for b in text.bytes().filter(|b| !b.is_ascii_whitespace()) {
            if distinct_n == 0 || (distinct_n == 1 && distinct_chars[0] != b) {
                distinct_chars[distinct_n] = b;
                distinct_n += 1;
                if distinct_n >= 2 {
                    break;
                }
            }
        }
        if distinct_n < 2 {
            return None;
        }
        let bytes = text.as_bytes();
        let mut best: Option<LoopScanInfo> = None;
        for p in self.min_cycle..=max_p {
            let tail = &bytes[n - p..];
            let mut run = 0usize;
            let mut i = n as isize - 2 * p as isize;
            while i >= 0 {
                let start = i as usize;
                if &bytes[start..start + p] == tail {
                    run += 1;
                    i -= p as isize;
                } else {
                    break;
                }
            }
            if run < 1 {
                continue;
            }
            let covered = (run + 1) * p;
            let coverage = covered as f64 / n as f64;
            let confidence = coverage.min(1.0);
            let sample_start = floor_char_boundary(text, n - p);
            let cand = LoopScanInfo {
                cycle: p,
                repeats: run + 1,
                coverage: (coverage * 1000.0).round() / 1000.0,
                phases: p,
                confidence: (confidence * 1000.0).round() / 1000.0,
                sample: text[sample_start..].chars().take(80).collect(),
            };
            let better = match &best {
                None => true,
                Some(b) => cand.confidence > b.confidence,
            };
            if better {
                best = Some(cand);
            }
        }
        let best = best?;
        if best.confidence < self.threshold {
            return None;
        }
        if let Some(last) = self.last_report {
            if last.elapsed() < self.cooldown {
                return None;
            }
        }
        self.episodes += 1;
        self.last_report = Some(Instant::now());
        Some(best)
    }
}

impl Default for ThinkingLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}
