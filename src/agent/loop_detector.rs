//! v5.2.1 thinking-stream repetition-trap detector (v5.6.9 port: fuzzy
//! sentence-level repetition for near-identical reworded loops).

use std::time::{Duration, Instant};

use super::sanitize::floor_char_boundary;

/// v5.2.1: anti-loop detection constants for streaming thinking output.
pub const LOOP_DETECTION_WINDOW: usize = 2400;
pub const LOOP_DETECTION_MIN_CYCLE: usize = 3;
pub const LOOP_DETECTION_MAX_CYCLE: usize = 800;
/// A periodic tail qualifies when it explains the window (coverage >=
/// threshold) AND spans at least LOOP_DETECTION_MIN_COVERED characters, or is
/// a long block repeated once (covered >= LOOP_DETECTION_LONG_COVERED). The
/// MIN_COVERED floor prevents tiny cycles (e.g. "Ok. Let me check. ") from
/// qualifying on coverage alone in a small window.
pub const LOOP_DETECTION_MIN_COVERED: usize = 240;
/// Long-cycle form: two identical copies of a very long block.
pub const LOOP_DETECTION_LONG_COVERED: usize = 800;
/// Sentence-level detector: rolling history size, minimum sentence length and
/// word count to be considered, and how many near-identical copies trip it.
/// This catches near-periodic loops whose cycle is broken by small rewordings
/// ("I have a complete understanding. Let me confirm the final integration
/// points before implementing." vs "Let me confirm the last integration
/// details before implementing."). Exact byte matching missed that class — the
/// same thought re-emerges with 1-2 changed words — so sentences are clustered
/// by word-level Jaccard similarity instead.
pub const LOOP_SENTENCE_WINDOW: usize = 6000;
pub const LOOP_SENTENCE_MIN_CHARS: usize = 30;
pub const LOOP_SENTENCE_MIN_WORDS: usize = 5;
pub const LOOP_SENTENCE_REPEATS: usize = 4;
/// Word-level Jaccard similarity at or above which two sentences count as the
/// "same" sentence for repetition counting. 0.75 tolerates 1-2 changed words
/// in a ~10-word sentence while staying far above unrelated-sentence scores.
pub const LOOP_SENTENCE_SIMILARITY: f64 = 0.75;
/// Order-aware similarity gate (longest-common-subsequence ratio over word
/// tokens). Jaccard alone is fooled by word salad drawn from a small
/// vocabulary (any two 10-word fragments share most word SETS); a real loop
/// re-emerges with its word ORDER intact, so requiring both gates keeps
/// legitimate varied prose from tripping the detector.
pub const LOOP_SENTENCE_ORDER_SIMILARITY: f64 = 0.7;
/// Characters that must arrive between two scans on the streaming hot path.
pub const LOOP_SCAN_INTERVAL_CHARS: usize = 48;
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

/// v5.2.1: client-side dynamic-programming repetition detector for thinking deltas.
///
/// Keeps a rolling window of the last LOOP_DETECTION_WINDOW thought characters
/// and, after each feed, scans every period p (3..=min(max_cycle, n/3)) for
/// the longest run of byte-identical p-sized blocks ending at the window tail:
///
/// * `coverage`: `(run + 1) * p / n` — how much of the recent window the
///   repetition explains;
/// * `phases`: number of independent phase offsets (`0..p-1`) whose characters
///   are ALL identical across the covered span — guards against false
///   positives on legitimately repetitive text (tables, code lists) where
///   only one alignment lines up;
/// * `confidence`: `coverage * phase_bonus`, capped at 1.0 (1 phase -> 0.8,
///   2 -> 0.9, 3+ -> 1.0).
///
/// Confidence >= LOOP_DETECTION_THRESHOLD reports a loop episode. One report
/// per episode, with cooldown-gated re-alerts while the loop continues.
///
/// v5.6.9 (port): additionally runs a FUZZY sentence-level scan — sentences
/// are clustered by word-level Jaccard similarity plus an order-aware token-LCS
/// gate, so near-identical reworded repetition traps (which never repeat
/// byte-identically) are also caught.
pub struct ThinkingLoopDetector {
    window: usize,
    threshold: f64,
    cooldown: Duration,
    min_cycle: usize,
    max_cycle: usize,
    buf: String,
    /// Longer history used only by the sentence-level detector.
    hist: String,
    since_scan: usize,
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
            hist: String::new(),
            since_scan: 0,
            last_report: None,
            episodes: 0,
        }
    }

    /// Test/diagnostic constructor with a custom cooldown.
    pub fn with_cooldown(cooldown: Duration) -> Self {
        let mut d = Self::new();
        d.cooldown = cooldown;
        d
    }

    /// True once enough new characters arrived since the last scan that a
    /// rescan is worthwhile (keeps the per-delta streaming cost bounded).
    pub fn scan_due(&self) -> bool {
        self.since_scan >= LOOP_SCAN_INTERVAL_CHARS
    }

    pub fn episodes(&self) -> u32 {
        self.episodes
    }

    /// Final scan at a stream boundary: unlike the incremental per-delta scan
    /// this also considers the last fragment (the stream ended — it is no
    /// longer mid-sentence), so a loop completing its final sentence right at
    /// the stream end is still caught.
    pub fn scan_final(&mut self) -> Option<LoopScanInfo> {
        self.scan_impl(true)
    }

    /// Append a thought delta, trimming the rolling window to `window` chars.
    pub fn feed(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.since_scan += delta.len();
        self.buf.push_str(delta);
        if self.buf.len() > self.window {
            let cut = self.buf.len() - self.window;
            let cut = floor_char_boundary(&self.buf, cut);
            self.buf.drain(..cut);
        }
        self.hist.push_str(delta);
        if self.hist.len() > LOOP_SENTENCE_WINDOW {
            let cut = self.hist.len() - LOOP_SENTENCE_WINDOW;
            let cut = floor_char_boundary(&self.hist, cut);
            self.hist.drain(..cut);
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.hist.clear();
        self.since_scan = 0;
        self.last_report = None;
        self.episodes = 0;
    }

    /// Scan the current window; returns Some(info) on a confident repetition
    /// (cooldown-gated per episode), None otherwise.
    pub fn scan(&mut self) -> Option<LoopScanInfo> {
        self.scan_impl(false)
    }

    fn scan_impl(&mut self, include_last_fragment: bool) -> Option<LoopScanInfo> {
        self.since_scan = 0;
        let best = self
            .periodic_scan()
            .or_else(|| self.sentence_scan(include_last_fragment))?;
        if let Some(last) = self.last_report {
            if last.elapsed() < self.cooldown {
                return None;
            }
        }
        self.episodes += 1;
        self.last_report = Some(Instant::now());
        Some(best)
    }

    /// Sentence-level repetition: the same long sentence produced
    /// `LOOP_SENTENCE_REPEATS`+ near-identical copies inside the recent
    /// history, even when the text around it varies (so no exact period exists)
    /// and even when the copies differ by a word or two. A real trap loop reached
    /// only 4 near-identical copies before the stream was cut, so the threshold is
    /// 4 (not the 5 an exact-match design would use).
    ///
    /// Byte-identical matching is deliberately NOT enough: real trap loops
    /// reword slightly between iterations ("the final integration points"
    /// becomes "the last integration details"), which broke exact matching and
    /// let the loop run for minutes. Sentences are therefore clustered by
    /// word-level Jaccard similarity (>= LOOP_SENTENCE_SIMILARITY against the
    /// cluster representative). With the bounded history (<= 6000 chars) and
    /// the min-words filter this is O(k^2) with a small k and cheap in practice.
    fn sentence_scan(&self, include_last_fragment: bool) -> Option<LoopScanInfo> {
        let all_frags: Vec<&str> = self.hist.split(['.', '!', '?', '\n']).collect();
        // Mid-stream the last fragment is still being generated; at a stream
        // boundary (scan_final) it is complete and must be counted too.
        let frags: &[&str] = if include_last_fragment {
            &all_frags[..]
        } else if all_frags.is_empty() {
            &[]
        } else {
            &all_frags[..all_frags.len() - 1]
        };
        let mut reps: Vec<(String, usize)> = Vec::new();
        for f in frags {
            let norm = f
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if norm.chars().count() < LOOP_SENTENCE_MIN_CHARS
                || norm.split(' ').count() < LOOP_SENTENCE_MIN_WORDS
            {
                continue;
            }
            // Only real SENTENCES qualify: a fragment must contain at least one
            // word of >= 3 chars. Without this, punctuation-free word salad
            // (streamed thinking often has no sentence punctuation at all) can
            // present a repeated 30+ char window as a "sentence" and false-fire.
            if !norm.split(' ').any(|w| w.chars().count() >= 3) {
                continue;
            }
            let wset: std::collections::HashSet<&str> = norm.split(' ').collect();
            let mut best: Option<(usize, f64)> = None;
            for (idx, (rep, _)) in reps.iter().enumerate() {
                let rep_set: std::collections::HashSet<&str> = rep.split(' ').collect();
                let inter = wset.intersection(&rep_set).count();
                let union = wset.union(&rep_set).count();
                let sim = if union == 0 {
                    0.0
                } else {
                    inter as f64 / union as f64
                };
                if sim < LOOP_SENTENCE_SIMILARITY {
                    continue;
                }
                // Order-aware second gate: word salad from a small vocabulary
                // passes Jaccard but not the token-LCS ratio (see const docs).
                let order = token_lcs_ratio(&norm, rep);
                if order < LOOP_SENTENCE_ORDER_SIMILARITY {
                    continue;
                }
                if best.map(|(_, s)| sim > s).unwrap_or(true) {
                    best = Some((idx, sim));
                }
            }
            match best {
                Some((idx, _)) => reps[idx].1 += 1,
                None => reps.push((norm, 1)),
            }
        }
        let (rep, n) = reps
            .iter()
            .filter(|(_, c)| *c >= LOOP_SENTENCE_REPEATS)
            .max_by_key(|(_, c)| *c)
            .cloned()?;
        let len = rep.chars().count();
        Some(LoopScanInfo {
            cycle: len,
            repeats: n,
            coverage: (((n * len) as f64 / self.hist.len().max(1) as f64).min(1.0) * 1000.0)
                .round()
                / 1000.0,
            phases: 1,
            confidence: 0.9,
            sample: rep.chars().take(80).collect(),
        })
    }

    fn periodic_scan(&self) -> Option<LoopScanInfo> {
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
            let repeats = run + 1;
            let covered = repeats * p;
            let coverage = covered as f64 / n as f64;
            // Qualification requires SUBSTANTIVE covered volume: a tiny cycle
            // (e.g. "Ok. Let me check. ") can reach coverage 1.0 on a small
            // window without being a repetition trap, so coverage alone never
            // qualifies. Real traps either fill the window (coverage >=
            // threshold AND covered >= MIN_COVERED) or are long blocks
            // repeated once (covered >= LONG_COVERED).
            let qualifies = (coverage >= self.threshold && covered >= LOOP_DETECTION_MIN_COVERED)
                || covered >= LOOP_DETECTION_LONG_COVERED;
            if !qualifies {
                continue;
            }
            let confidence = coverage.min(1.0).max(self.threshold + 0.05);
            let sample_start = floor_char_boundary(text, n - p);
            let cand = LoopScanInfo {
                cycle: p,
                repeats,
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
        best
    }
}

impl Default for ThinkingLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Longest-common-subsequence length of two word-token sequences divided by
/// the longer sequence length — an order-aware similarity in [0, 1].
/// Identical sequences score 1.0; a single substituted word in a 10-word
/// sentence scores ~0.9; unrelated word salad from a small vocabulary scores
/// well below 0.7 even when its word SETS overlap heavily.
fn token_lcs_ratio(a: &str, b: &str) -> f64 {
    let aw: Vec<&str> = a.split(' ').collect();
    let bw: Vec<&str> = b.split(' ').collect();
    if aw.is_empty() || bw.is_empty() {
        return 0.0;
    }
    // Rolling DP rows (O(min) space, O(n*m) time; sentences are <= ~20 tokens
    // after the min-words filter, so this is negligible).
    let mut prev = vec![0usize; bw.len() + 1];
    let mut cur = vec![0usize; bw.len() + 1];
    for ai in &aw {
        cur[0] = 0;
        for (j, bwj) in bw.iter().enumerate() {
            cur[j + 1] = if ai == bwj {
                prev[j] + 1
            } else {
                prev[j + 1].max(cur[j])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let lcs = prev[bw.len()];
    let longest = aw.len().max(bw.len());
    lcs as f64 / longest as f64
}