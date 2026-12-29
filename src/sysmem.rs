//! Adaptive memory, smart tab lifecycle, and power telemetry for HYUN WebEco 2.0.
//! Reads Windows physical memory pressure and AC/battery state on demand without
//! creating extra background polling threads.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

#[repr(C)]
struct SystemPowerStatus {
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    system_status_flag: u8,
    battery_life_time: u32,
    battery_full_life_time: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemPowerStatus(lp_system_power_status: *mut SystemPowerStatus) -> i32;
}

/// User-selectable WebEco 2.0 operating profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EcoMode {
    Performance,
    #[default]
    Balanced,
    Extreme,
}

/// Privacy-preserving boolean activity flags reported by a web page.
/// Never stores or transmits user text, passwords, form values, or filenames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabProtect {
    /// Unsaved form input, textarea, contenteditable, rich text editor, or beforeunload guard.
    pub dirty: bool,
    /// Active file upload in flight or file picker selection attached.
    pub uploading: bool,
    /// Active WebRTC peer connection or live camera/microphone/screen capture track.
    pub call: bool,
    /// Active HTML5 video playback (including muted video).
    pub video_playing: bool,
}

impl TabProtect {
    pub const DIRTY: u8 = 1 << 0;
    pub const UPLOADING: u8 = 1 << 1;
    pub const CALL: u8 = 1 << 2;
    pub const VIDEO: u8 = 1 << 3;

    pub fn from_mask(mask: u8) -> Self {
        Self {
            dirty: (mask & Self::DIRTY) != 0,
            uploading: (mask & Self::UPLOADING) != 0,
            call: (mask & Self::CALL) != 0,
            video_playing: (mask & Self::VIDEO) != 0,
        }
    }

    pub fn merge(self, other: Self) -> Self {
        Self {
            dirty: self.dirty || other.dirty,
            uploading: self.uploading || other.uploading,
            call: self.call || other.call,
            video_playing: self.video_playing || other.video_playing,
        }
    }

    pub fn blocks_suspend(self) -> bool {
        self.dirty || self.uploading || self.call
    }

    pub fn blocks_discard(self) -> bool {
        self.dirty || self.uploading || self.call || self.video_playing
    }
}

/// Temperature tier for Smart Tab Management.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabTemp {
    /// Active, protected, or recently/frequently switched tab: keep warm & untrimmed.
    Hot,
    /// Background tab that may be revisited soon: eligible for one gentle low-memory trim.
    Warm,
    /// Inactive background tab past sleep threshold: eligible for safe TrySuspend.
    Cold,
}

#[derive(Clone, Copy, Debug)]
struct TabActivity {
    last_active: Instant,
    switch_score: u32,
    last_trimmed: Option<Instant>,
}

/// Tracks recent tab switches, toggle frequency, and per-tab trim cooldowns.
#[derive(Default)]
pub struct TabTracker {
    entries: HashMap<u64, TabActivity>,
}

impl TabTracker {
    pub fn record_leave(&mut self, old_id: u64, now: Instant) {
        let e = self.entries.entry(old_id).or_insert(TabActivity {
            last_active: now,
            switch_score: 0,
            last_trimmed: None,
        });
        if now.saturating_duration_since(e.last_active) > Duration::from_secs(60) {
            e.switch_score /= 2;
        }
        e.last_active = now;
    }

    pub fn record_enter(&mut self, new_id: u64, now: Instant) {
        if let Some(e) = self.entries.get_mut(&new_id) {
            // Returning to a tab within 45s indicates active back-and-forth switching.
            if now.saturating_duration_since(e.last_active) <= Duration::from_secs(45) {
                e.switch_score = e.switch_score.saturating_add(1).min(8);
            } else {
                e.switch_score /= 2;
            }
            e.last_active = now;
        } else {
            self.entries.insert(new_id, TabActivity {
                last_active: now,
                switch_score: 0,
                last_trimmed: None,
            });
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }

    pub fn mark_trimmed(&mut self, id: u64, now: Instant) {
        let e = self.entries.entry(id).or_insert(TabActivity {
            last_active: now,
            switch_score: 0,
            last_trimmed: None,
        });
        e.last_trimmed = Some(now);
    }

    pub fn can_trim(&self, id: u64, now: Instant, cooldown_secs: u64) -> bool {
        self.entries
            .get(&id)
            .and_then(|e| e.last_trimmed)
            .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(cooldown_secs))
    }

    /// Compute the set of background tab IDs that should stay `Hot` right now.
    /// `base_hot`: unconditional most-recent slots; `freq_hot`: extra slots reserved for
    /// tabs the user actively switches back and forth between (`switch_score >= 1`).
    pub fn hot_ids(&self, active_id: u64, now: Instant, base_hot: usize, freq_hot: usize, window_secs: u64) -> Vec<u64> {
        let max_hot = base_hot.saturating_add(freq_hot);
        if max_hot == 0 || window_secs == 0 {
            return Vec::new();
        }
        let window = Duration::from_secs(window_secs);
        let mut frequent: Vec<(u64, u32, Instant)> = Vec::new();
        let mut recent: Vec<(u64, Instant)> = Vec::new();
        for (&id, a) in &self.entries {
            if id == active_id {
                continue;
            }
            let age = now.saturating_duration_since(a.last_active);
            if a.switch_score >= 1 && age < window + window {
                frequent.push((id, a.switch_score, a.last_active));
            } else if age < window {
                recent.push((id, a.last_active));
            }
        }
        frequent.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
        recent.sort_by(|a, b| b.1.cmp(&a.1));
        let mut out = Vec::with_capacity(max_hot);
        for (id, _, _) in frequent.into_iter().take(max_hot) {
            out.push(id);
        }
        let rem = base_hot.saturating_sub(out.len());
        for (id, _) in recent.into_iter().take(rem) {
            out.push(id);
        }
        out
    }

    pub fn classify(is_active: bool, is_protected: bool, is_hot: bool, idle: Duration, sleep: Duration) -> TabTemp {
        if is_active || is_protected || is_hot {
            TabTemp::Hot
        } else if idle >= sleep {
            TabTemp::Cold
        } else {
            TabTemp::Warm
        }
    }
}

/// Snapshot of system memory, power and CPU capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemHealth {
    pub total_ram_mb: u64,
    pub avail_ram_mb: u64,
    pub mem_load_pct: u32,
    pub on_battery: bool,
    pub power_saver: bool,
    pub battery_pct: u8,
    pub cpu_cores: usize,
}

impl Default for SystemHealth {
    fn default() -> Self {
        Self {
            total_ram_mb: 8192,
            avail_ram_mb: 4096,
            mem_load_pct: 50,
            on_battery: false,
            power_saver: false,
            battery_pct: 255,
            cpu_cores: 4,
        }
    }
}

impl SystemHealth {
    pub fn sample() -> Self {
        let mut h = Self {
            cpu_cores: std::thread::available_parallelism().map_or(4, |n| n.get()),
            ..Self::default()
        };
        unsafe {
            let mut ms = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
            if GlobalMemoryStatusEx(&mut ms).is_ok() {
                h.total_ram_mb = ms.ullTotalPhys / (1024 * 1024);
                h.avail_ram_mb = ms.ullAvailPhys / (1024 * 1024);
                h.mem_load_pct = ms.dwMemoryLoad;
            }
            let mut ps = SystemPowerStatus {
                ac_line_status: 255,
                battery_flag: 255,
                battery_life_percent: 255,
                system_status_flag: 0,
                battery_life_time: u32::MAX,
                battery_full_life_time: u32::MAX,
            };
            if GetSystemPowerStatus(&mut ps) != 0 {
                h.on_battery = ps.ac_line_status == 0;
                h.power_saver = (ps.system_status_flag & 1) != 0;
                h.battery_pct = ps.battery_life_percent;
            }
        }
        h
    }
}

/// Memory pressure tier transitioned with dual-threshold hysteresis to avoid oscillation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PressureTier {
    Abundant,
    #[default]
    Normal,
    High,
    Critical,
}

impl PressureTier {
    pub fn update(self, h: SystemHealth, over_limit: bool) -> Self {
        let enter_critical = h.mem_load_pct >= 90 || h.avail_ram_mb < 1024;
        let stay_critical = h.mem_load_pct > 84 || h.avail_ram_mb < 1408;
        if enter_critical || (self == Self::Critical && stay_critical) {
            return Self::Critical;
        }
        let enter_high = h.mem_load_pct >= 80 || h.avail_ram_mb < 2048 || over_limit;
        let stay_high = h.mem_load_pct > 74 || h.avail_ram_mb < 2560 || over_limit;
        if enter_high || (matches!(self, Self::High | Self::Critical) && stay_high) {
            return Self::High;
        }
        let enter_abundant = h.mem_load_pct <= 62 && h.avail_ram_mb >= 4096 && !over_limit && !h.on_battery && !h.power_saver;
        let stay_abundant = h.mem_load_pct < 68 && h.avail_ram_mb >= 3584 && !over_limit && !h.on_battery && !h.power_saver;
        if enter_abundant || (self == Self::Abundant && stay_abundant) {
            return Self::Abundant;
        }
        Self::Normal
    }
}

/// Runtime WebEco 2.0 thresholds derived from mode, pressure tier, power state, and open tab count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptivePolicy {
    pub mode: EcoMode,
    pub sleep_secs: u64,
    pub hot_tab_count: usize,
    pub hot_freq_bonus: usize,
    pub hot_window_secs: u64,
    /// Minimum idle time a non-Hot Warm tab waits before `sync()` lowers its memory target,
    /// preventing immediate evict/re-fault churn on quick tab switches.
    pub warm_grace_secs: u64,
    pub bg_tidy_enabled: bool,
    /// Whether the active foreground tab (including YouTube playback) should pulse `LOW` memory target.
    /// Disabled under Abundant/Normal RAM in Balanced/Performance to eliminate active soft page-fault churn.
    pub fg_low_trim: bool,
    /// Whether still-awake (unsuspended) background tabs should be pinned to `LOW` before `TrySuspend` freezes them.
    /// Disabled under Abundant/Normal RAM in Balanced/Performance so background JS timers do not thrash soft faults.
    pub bg_low_before_suspend: bool,
    pub tab_trim_cooldown_secs: u64,
    /// Strictly `None` whenever `user_discard_min == 0` ("Never").
    pub auto_discard_secs: Option<u64>,
    pub video_startup_wait_secs: u64,
    pub video_startup_rebound_mb: u64,
    pub video_startup_trigger_mb: u64,
    pub video_steady_cooldown_secs: u64,
    pub video_steady_rebound_mb: u64,
    pub video_steady_min_mb: u64,
    pub reclaim_cooldown_secs: u64,
}

impl AdaptivePolicy {
    pub fn compute(
        mode: EcoMode,
        tier: PressureTier,
        h: SystemHealth,
        tab_count: usize,
        browser_ram_mb: u64,
        user_sleep_secs: u64,
        user_discard_min: u64,
    ) -> Self {
        let many_tabs = tab_count >= 12;
        let mid_tabs = tab_count >= 6;
        let battery = h.on_battery || h.power_saver;

        // P0 data-safety invariant: NEVER override user's "Never" (discard_min == 0),
        // even under Critical memory pressure or in Extreme Saver mode.
        let auto_discard_secs = (user_discard_min > 0).then(|| user_discard_min.saturating_mul(60));

        let (sleep_cap, hot_tab_count, hot_freq_bonus, hot_window_secs, warm_grace_secs, bg_tidy_enabled, base_tab_cooldown) = match mode {
            EcoMode::Performance => {
                let cap = match tier {
                    PressureTier::Critical => 20,
                    PressureTier::High => 45,
                    PressureTier::Normal | PressureTier::Abundant => user_sleep_secs.max(60),
                };
                let (hot, bonus, win, grace) = match tier {
                    PressureTier::Abundant => (3, 1, 60, 8),
                    PressureTier::Normal => (3, 1, 45, 6),
                    PressureTier::High => (2, 1, 25, 3),
                    PressureTier::Critical => (1, 0, 10, 0),
                };
                let tidy = matches!(tier, PressureTier::High | PressureTier::Critical);
                (cap, hot, bonus, win, grace, tidy, 120)
            }
            EcoMode::Balanced => {
                let cap = match tier {
                    PressureTier::Critical => 5,
                    PressureTier::High => if mid_tabs { 8 } else { 12 },
                    PressureTier::Normal => if many_tabs { 12 } else if mid_tabs { 14 } else { 18 },
                    PressureTier::Abundant => if many_tabs { 14 } else if mid_tabs { 16 } else { 20 },
                };
                // Keep 1 recent tab warm unconditionally and expand up to 3 Hot tabs when
                // the user actively toggles back and forth between tabs; gently trim bonus
                // Hot slots under heavy browser RAM without starving the most-recent tab or
                // prematurely evicting settling pages (avoids Facebook / 5-web page-fault spikes).
                let (hot, mut bonus, win, grace) = match tier {
                    PressureTier::Abundant => (1, 2, 30, 5),
                    PressureTier::Normal => (1, 2, 20, 4),
                    PressureTier::High => (1, 1, 10, 2),
                    PressureTier::Critical => (0, 1, 5, 0),
                };
                if browser_ram_mb >= 600 {
                    bonus = 0;
                } else if browser_ram_mb >= 450 {
                    bonus = bonus.min(1);
                }
                // One post-load GC while pages are resident keeps Commit low; `TrySuspend` then
                // freezes idle background tabs cleanly before `LOW` target is applied.
                (cap, hot, bonus, win, grace, true, 90)
            }
            EcoMode::Extreme => {
                let cap = match tier {
                    PressureTier::Critical => 5,
                    PressureTier::High => 8,
                    PressureTier::Normal | PressureTier::Abundant => 15,
                };
                let (hot, bonus, win) = match tier {
                    PressureTier::Abundant | PressureTier::Normal => (0, 1, 8),
                    PressureTier::High | PressureTier::Critical => (0, 0, 0),
                };
                (cap, hot, bonus, win, 0, true, 45)
            }
        };

        let sleep_secs = match mode {
            EcoMode::Performance if matches!(tier, PressureTier::Abundant | PressureTier::Normal) => user_sleep_secs.max(5),
            _ => user_sleep_secs.min(sleep_cap).max(5),
        };
        // When running on battery, avoid aggressive trim churn that burns CPU/disk I/O.
        let tab_trim_cooldown_secs = if battery { base_tab_cooldown.max(120) } else { base_tab_cooldown };

        let (video_startup_wait_secs, video_startup_rebound_mb, video_startup_trigger_mb) = match (mode, tier) {
            (EcoMode::Performance, PressureTier::Abundant | PressureTier::Normal) => (10, 44, 340),
            (EcoMode::Performance, _) => (7, 30, 275),
            (EcoMode::Balanced, PressureTier::Abundant) => (5, 22, 245),
            (EcoMode::Balanced, PressureTier::Normal) => (5, 22, 240),
            (EcoMode::Balanced, PressureTier::High) => (5, 20, 230),
            (EcoMode::Balanced, PressureTier::Critical) => (4, 18, 210),
            (EcoMode::Extreme, _) => (4, 18, 220),
        };

        let (mut video_steady_cooldown_secs, video_steady_rebound_mb, video_steady_min_mb) = match (mode, tier) {
            (EcoMode::Performance, PressureTier::Abundant) => (70, 56, 350),
            (EcoMode::Performance, PressureTier::Normal) => (55, 48, 325),
            (EcoMode::Performance, PressureTier::High) => (35, 36, 285),
            (EcoMode::Performance, PressureTier::Critical) => (20, 26, 245),
            (EcoMode::Balanced, PressureTier::Abundant) => (42, 38, 275),
            (EcoMode::Balanced, PressureTier::Normal) => (34, 34, 260),
            (EcoMode::Balanced, PressureTier::High) => (22, 28, 245),
            (EcoMode::Balanced, PressureTier::Critical) => (15, 22, 220),
            (EcoMode::Extreme, PressureTier::Abundant | PressureTier::Normal) => (24, 26, 230),
            (EcoMode::Extreme, PressureTier::High) => (18, 22, 215),
            (EcoMode::Extreme, PressureTier::Critical) => (12, 20, 200),
        };
        if battery && tier != PressureTier::Critical {
            video_steady_cooldown_secs = video_steady_cooldown_secs.max(50);
        }

        let mut reclaim_cooldown_secs = match (mode, tier) {
            (EcoMode::Performance, PressureTier::Abundant | PressureTier::Normal) => 180,
            (EcoMode::Performance, PressureTier::High) => 90,
            (EcoMode::Performance, PressureTier::Critical) => 45,
            (EcoMode::Balanced, PressureTier::Abundant) => 120,
            (EcoMode::Balanced, PressureTier::Normal) => 90,
            (EcoMode::Balanced, PressureTier::High) => 60,
            (EcoMode::Balanced, PressureTier::Critical) => 35,
            (EcoMode::Extreme, PressureTier::Abundant | PressureTier::Normal) => 60,
            (EcoMode::Extreme, PressureTier::High) => 40,
            (EcoMode::Extreme, PressureTier::Critical) => 25,
        };
        if battery && tier != PressureTier::Critical {
            reclaim_cooldown_secs = reclaim_cooldown_secs.max(120);
        }

        let fg_low_trim = match mode {
            EcoMode::Performance => matches!(tier, PressureTier::High | PressureTier::Critical),
            EcoMode::Balanced => matches!(tier, PressureTier::High | PressureTier::Critical) || browser_ram_mb >= 480,
            EcoMode::Extreme => true,
        };
        let bg_low_before_suspend = match mode {
            EcoMode::Performance => false,
            EcoMode::Balanced => matches!(tier, PressureTier::High | PressureTier::Critical),
            EcoMode::Extreme => true,
        };

        Self {
            mode,
            sleep_secs,
            hot_tab_count,
            hot_freq_bonus,
            hot_window_secs,
            warm_grace_secs,
            bg_tidy_enabled,
            fg_low_trim,
            bg_low_before_suspend,
            tab_trim_cooldown_secs,
            auto_discard_secs,
            video_startup_wait_secs,
            video_startup_rebound_mb,
            video_startup_trigger_mb,
            video_steady_cooldown_secs,
            video_steady_rebound_mb,
            video_steady_min_mb,
            reclaim_cooldown_secs,
        }
    }
}

/// Init-only WebView2 engine parameters chosen from system hardware at environment creation.
/// Note: WebView2 AdditionalBrowserArguments cannot be changed dynamically after env creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineProfile {
    pub mse_video_mb: u32,
    pub mse_audio_mb: u32,
    pub raster_threads: u32,
    pub bfcache_size: u32,
    pub bfcache_ttl_secs: u32,
}

impl EngineProfile {
    pub fn for_system(h: SystemHealth) -> Self {
        let low_ram = h.total_ram_mb <= 6144;
        let ample_ram = h.total_ram_mb >= 24_576 && h.avail_ram_mb >= 8192;
        Self {
            // 36/4 MB verified with 0 drops and 0 waits on both 1080p60 and 4K60 while cutting Commit;
            // 24+ GiB systems get 48/6 MB for extra seeking headroom.
            mse_video_mb: if ample_ram { 48 } else { 36 },
            mse_audio_mb: if ample_ram { 6 } else { 4 },
            raster_threads: if h.cpu_cores <= 4 { 1 } else { 2 },
            bfcache_size: if low_ram { 1 } else { 2 },
            bfcache_ttl_secs: if low_ram { 120 } else { 180 },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_tier_uses_hysteresis_and_battery_awareness() {
        let abundant = SystemHealth { total_ram_mb: 16384, avail_ram_mb: 8000, mem_load_pct: 51, on_battery: false, power_saver: false, battery_pct: 100, cpu_cores: 16 };
        let t = PressureTier::Normal.update(abundant, false);
        assert_eq!(t, PressureTier::Abundant);
        // Inside hysteresis band (65% load, 3800 MB free): stays Abundant instead of chattering.
        let mid = SystemHealth { mem_load_pct: 65, avail_ram_mb: 3800, ..abundant };
        assert_eq!(t.update(mid, false), PressureTier::Abundant);
        // Crossing exit threshold moves to Normal.
        let warm = SystemHealth { mem_load_pct: 70, avail_ram_mb: 3200, ..abundant };
        let t = t.update(warm, false);
        assert_eq!(t, PressureTier::Normal);
        // Battery mode does not stay Abundant.
        let bat = SystemHealth { on_battery: true, ..abundant };
        assert_eq!(PressureTier::Abundant.update(bat, false), PressureTier::Normal);
        // High and Critical enter and hold with hysteresis.
        let high = SystemHealth { mem_load_pct: 82, avail_ram_mb: 1900, ..abundant };
        let t = t.update(high, false);
        assert_eq!(t, PressureTier::High);
        let hold_high = SystemHealth { mem_load_pct: 76, avail_ram_mb: 2300, ..abundant };
        assert_eq!(t.update(hold_high, false), PressureTier::High);
        let crit = SystemHealth { mem_load_pct: 92, avail_ram_mb: 900, ..abundant };
        let t = t.update(crit, false);
        assert_eq!(t, PressureTier::Critical);
        let hold_crit = SystemHealth { mem_load_pct: 86, avail_ram_mb: 1200, ..abundant };
        assert_eq!(t.update(hold_crit, false), PressureTier::Critical);
    }

    #[test]
    fn p0_never_overrides_discard_never_even_under_critical_pressure_or_extreme_mode() {
        let crit = SystemHealth { total_ram_mb: 8192, avail_ram_mb: 512, mem_load_pct: 95, on_battery: true, power_saver: true, battery_pct: 15, cpu_cores: 8 };
        for mode in [EcoMode::Performance, EcoMode::Balanced, EcoMode::Extreme] {
            for tier in [PressureTier::Abundant, PressureTier::Normal, PressureTier::High, PressureTier::Critical] {
                let p = AdaptivePolicy::compute(mode, tier, crit, 25, 600, 30, 0);
                assert_eq!(p.auto_discard_secs, None, "mode={mode:?} tier={tier:?} must respect discard_min=0");
                let p_explicit = AdaptivePolicy::compute(mode, tier, crit, 25, 600, 30, 15);
                assert_eq!(p_explicit.auto_discard_secs, Some(900));
            }
        }
    }

    #[test]
    fn webeco_three_modes_and_battery_policy_differ_meaningfully() {
        let abundant = SystemHealth { total_ram_mb: 16384, avail_ram_mb: 8000, mem_load_pct: 50, on_battery: false, power_saver: false, battery_pct: 100, cpu_cores: 16 };
        let perf = AdaptivePolicy::compute(EcoMode::Performance, PressureTier::Abundant, abundant, 10, 200, 30, 0);
        let bal = AdaptivePolicy::compute(EcoMode::Balanced, PressureTier::Abundant, abundant, 10, 200, 30, 0);
        let bal_heavy = AdaptivePolicy::compute(EcoMode::Balanced, PressureTier::Abundant, abundant, 5, 520, 30, 0);
        let ext = AdaptivePolicy::compute(EcoMode::Extreme, PressureTier::Abundant, abundant, 10, 200, 30, 0);
        assert!(perf.hot_tab_count + perf.hot_freq_bonus > bal.hot_tab_count + bal.hot_freq_bonus);
        assert!(bal.hot_tab_count + bal.hot_freq_bonus > ext.hot_tab_count + ext.hot_freq_bonus);
        assert!(bal_heavy.hot_freq_bonus < bal.hot_freq_bonus && bal_heavy.hot_tab_count == 1);
        assert!(perf.warm_grace_secs > bal.warm_grace_secs && bal.warm_grace_secs > ext.warm_grace_secs);
        assert!(!perf.bg_tidy_enabled && bal.bg_tidy_enabled && ext.bg_tidy_enabled);
        assert!(perf.video_steady_cooldown_secs > bal.video_steady_cooldown_secs && bal.video_steady_cooldown_secs > ext.video_steady_cooldown_secs);
        assert!(ext.sleep_secs <= bal.sleep_secs && bal.sleep_secs <= perf.sleep_secs);
        // Battery mode lengthens cooldowns rather than causing trim churn.
        let bat = SystemHealth { on_battery: true, ..abundant };
        let bal_bat = AdaptivePolicy::compute(EcoMode::Balanced, PressureTier::Normal, bat, 6, 200, 30, 0);
        assert!(bal_bat.video_steady_cooldown_secs >= 50);
        assert!(bal_bat.tab_trim_cooldown_secs >= 120);
        assert!(bal_bat.reclaim_cooldown_secs >= 120);
    }

    #[test]
    fn smart_tab_tracker_hot_warm_cold_and_cooldown() {
        let mut tr = TabTracker::default();
        let t0 = Instant::now();
        // Returning to tab 1 twice marks it as frequently switched (score >= 2).
        tr.record_leave(1, t0);
        tr.record_enter(2, t0 + Duration::from_secs(1));
        tr.record_leave(2, t0 + Duration::from_secs(2));
        tr.record_enter(1, t0 + Duration::from_secs(3));
        tr.record_leave(1, t0 + Duration::from_secs(4));
        tr.record_enter(1, t0 + Duration::from_secs(5));
        tr.record_leave(1, t0 + Duration::from_secs(6));
        tr.record_leave(3, t0 + Duration::from_secs(7));
        tr.record_leave(4, t0 + Duration::from_secs(8));
        // Top 2 hot tabs from active=5 with base_hot=2, freq_hot=1: tab 1 (frequent) and tab 4 (most recent).
        let hot = tr.hot_ids(5, t0 + Duration::from_secs(9), 2, 1, 30);
        assert_eq!(hot, vec![1, 4]);
        // With base_hot=1, freq_hot=2: frequent tabs expand hot set up to 3.
        let hot_bal = tr.hot_ids(5, t0 + Duration::from_secs(9), 1, 2, 30);
        assert_eq!(hot_bal, vec![1]);
        assert_eq!(TabTracker::classify(true, false, false, Duration::from_secs(999), Duration::from_secs(30)), TabTemp::Hot);
        assert_eq!(TabTracker::classify(false, true, false, Duration::from_secs(999), Duration::from_secs(30)), TabTemp::Hot);
        assert_eq!(TabTracker::classify(false, false, true, Duration::from_secs(999), Duration::from_secs(30)), TabTemp::Hot);
        assert_eq!(TabTracker::classify(false, false, false, Duration::from_secs(10), Duration::from_secs(30)), TabTemp::Warm);
        assert_eq!(TabTracker::classify(false, false, false, Duration::from_secs(30), Duration::from_secs(30)), TabTemp::Cold);
        // Per-tab cooldown prevents repeated trimming.
        assert!(tr.can_trim(3, t0 + Duration::from_secs(10), 90));
        tr.mark_trimmed(3, t0 + Duration::from_secs(10));
        assert!(!tr.can_trim(3, t0 + Duration::from_secs(50), 90));
        assert!(tr.can_trim(3, t0 + Duration::from_secs(101), 90));
        tr.remove(3);
        assert!(tr.can_trim(3, t0 + Duration::from_secs(50), 90));
    }

    #[test]
    fn tab_protect_mask_and_guards() {
        assert!(!TabProtect::from_mask(0).blocks_suspend());
        assert!(!TabProtect::from_mask(0).blocks_discard());
        for bit in [TabProtect::DIRTY, TabProtect::UPLOADING, TabProtect::CALL] {
            let p = TabProtect::from_mask(bit);
            assert!(p.blocks_suspend() && p.blocks_discard());
        }
        let vid = TabProtect::from_mask(TabProtect::VIDEO);
        assert!(!vid.blocks_suspend() && vid.blocks_discard());
        let merged = TabProtect::from_mask(TabProtect::DIRTY).merge(TabProtect::from_mask(TabProtect::CALL));
        assert!(merged.dirty && merged.call && !merged.uploading && merged.blocks_suspend());
    }

    #[test]
    fn engine_profile_adapts_to_hardware() {
        let low = SystemHealth { total_ram_mb: 4096, avail_ram_mb: 1500, cpu_cores: 4, ..SystemHealth::default() };
        let mid = SystemHealth { total_ram_mb: 16384, avail_ram_mb: 8000, cpu_cores: 20, ..SystemHealth::default() };
        let big = SystemHealth { total_ram_mb: 32768, avail_ram_mb: 16000, cpu_cores: 16, ..SystemHealth::default() };
        assert_eq!(EngineProfile::for_system(low), EngineProfile { mse_video_mb: 36, mse_audio_mb: 4, raster_threads: 1, bfcache_size: 1, bfcache_ttl_secs: 120 });
        assert_eq!(EngineProfile::for_system(mid), EngineProfile { mse_video_mb: 36, mse_audio_mb: 4, raster_threads: 2, bfcache_size: 2, bfcache_ttl_secs: 180 });
        assert_eq!(EngineProfile::for_system(big), EngineProfile { mse_video_mb: 48, mse_audio_mb: 6, raster_threads: 2, bfcache_size: 2, bfcache_ttl_secs: 180 });
    }
}
