/// Rolling round-trip statistics for the footer. Pure value type so it is trivially testable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LatencyStats {
    pub samples_ms: Vec<f64>,
    pub completion_times: Vec<f64>,
    pub requests: u64,
    pub failures: u64,
    pub stale_discarded: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl LatencyStats {
    /// Published price for jev-1.13: $0.042 per million input tokens; output tokens are free.
    pub const USD_PER_INPUT_TOKEN: f64 = 0.042 / 1_000_000.0;
    pub const MAX_SAMPLES: usize = 1_000;
    pub const RATE_WINDOW_SECONDS: f64 = 10.0;

    pub fn last_ms(&self) -> Option<f64> {
        self.samples_ms.last().copied()
    }

    pub fn p50_ms(&self) -> Option<f64> {
        self.percentile(50.0)
    }

    pub fn p95_ms(&self) -> Option<f64> {
        self.percentile(95.0)
    }

    pub fn estimated_cost_usd(&self) -> f64 {
        (self.input_tokens as f64) * Self::USD_PER_INPUT_TOKEN
    }

    pub fn tokens_per_decision(&self) -> f64 {
        if self.requests == 0 {
            0.0
        } else {
            ((self.input_tokens + self.output_tokens) as f64) / (self.requests as f64)
        }
    }

    pub fn record_success(
        &mut self,
        latency_ms: f64,
        input_tokens: u64,
        output_tokens: u64,
        at_time: f64,
    ) {
        self.requests += 1;
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        if latency_ms.is_finite() && latency_ms >= 0.0 {
            self.samples_ms.push(latency_ms);
            if self.samples_ms.len() > Self::MAX_SAMPLES {
                self.samples_ms.remove(0);
            }
        }
        if at_time.is_finite() {
            self.completion_times.push(at_time);
            let newest = self
                .completion_times
                .iter()
                .copied()
                .fold(at_time, f64::max);
            self.completion_times
                .retain(|&t| t >= newest - Self::RATE_WINDOW_SECONDS);
            if self.completion_times.len() > Self::MAX_SAMPLES {
                self.completion_times.remove(0);
            }
        }
    }

    pub fn record_failure(&mut self) {
        self.requests += 1;
        self.failures += 1;
    }

    pub fn record_stale(&mut self) {
        self.stale_discarded += 1;
    }

    /// Decisions completed per second over the trailing window.
    pub fn decisions_per_second(&self, now: f64) -> f64 {
        if !now.is_finite() {
            return 0.0;
        }
        let recent: Vec<f64> = self
            .completion_times
            .iter()
            .copied()
            .filter(|&t| t >= now - Self::RATE_WINDOW_SECONDS && t <= now)
            .collect();
        if recent.len() <= 1 {
            return recent.len() as f64;
        }
        let first = recent.iter().copied().fold(f64::INFINITY, f64::min);
        let span = (now - first).max(1.0);
        (recent.len() as f64) / span
    }

    pub fn percentile(&self, p: f64) -> Option<f64> {
        if self.samples_ms.is_empty() || !p.is_finite() {
            return None;
        }
        let mut sorted = self.samples_ms.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let clamped = p.clamp(0.0, 100.0);
        let rank = (((sorted.len() - 1) as f64) * clamped / 100.0).round() as usize;
        sorted.get(rank.min(sorted.len() - 1)).copied()
    }
}
