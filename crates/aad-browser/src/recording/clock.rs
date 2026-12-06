//! Bounded mapping between the clocks a recording sees.
//!
//! An action is timestamped by the page (`performance.now()`), a request by
//! CDP (`Network.*.timestamp`, the browser's monotonic seconds), and both must
//! be compared in the recorder process's own timeline. Each source is sampled
//! with a host-time bracket around the read, so a mapped value is an interval,
//! never a point. Missing, stale, conflicting or wide intervals stay visible
//! instead of being smoothed away with a wall-clock guess.

use serde_json::{json, Value};
use std::collections::HashMap;

/// Why a source time cannot be mapped to a bounded host interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockStatus {
    /// The interval is backed by a persisted sample.
    Mapped,
    /// No sample for this source yet.
    Missing,
    /// Samples disagree (for example a wall-clock jump).
    Conflict,
    /// The interval is wider than the precision floor.
    Uncertain,
    /// The newest sample is older than the freshness window.
    Stale,
}

impl ClockStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ClockStatus::Mapped => "mapped",
            ClockStatus::Missing => "missing",
            ClockStatus::Conflict => "conflict",
            ClockStatus::Uncertain => "uncertain",
            ClockStatus::Stale => "stale",
        }
    }
}

/// Which source clock a time came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockSource {
    /// CDP `Network.*.timestamp` / `Performance.getMetrics` monotonic seconds.
    Cdp,
    /// Page `performance.timeOrigin + performance.now()`.
    Performance,
}

impl ClockSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ClockSource::Cdp => "cdp",
            ClockSource::Performance => "performance",
        }
    }
}

/// The single contract for a time used in attribution: the original source
/// value, which source it came from, whether it could be mapped, the version of
/// the clock map it was computed from and the sample that established that
/// version, and the optional mapped interval. A missing or conflicted mapping
/// keeps its identity and version so a decision can be audited offline instead
/// of being re-derived from live state.
#[derive(Clone, Debug, PartialEq)]
pub struct ClockEvidence {
    pub source: ClockSource,
    /// Stable identity of the sampled source, e.g. `cdp:page:session`.
    pub source_identity: String,
    /// The original source clock value, in milliseconds.
    pub source_ms: f64,
    pub status: ClockStatus,
    /// Version of the clock map this evidence was computed from.
    pub version: u64,
    /// Reference of the persisted sample that established this version.
    pub sample_ref: Option<String>,
    /// The mapped host interval when `status` is `Mapped`.
    pub interval: Option<MappedTime>,
}

impl ClockEvidence {
    pub fn is_mapped(&self) -> bool {
        self.status == ClockStatus::Mapped
    }

    pub fn to_json(&self) -> Value {
        json!({
            "source":self.source.as_str(),
            "source_identity":self.source_identity,
            "source_ms":self.source_ms,
            "status":self.status.as_str(),
            "version":self.version,
            "sample_ref":self.sample_ref,
            "interval":self.interval.map(|mapped| json!({
                "lo_ms":mapped.lo_ms,"hi_ms":mapped.hi_ms
            })),
        })
    }
}

/// The ref a persisted clock sample is written under.
pub fn sample_ref(version: u64) -> Option<String> {
    (version > 0).then(|| format!("clock-{version}"))
}

/// A mapped host-time interval, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MappedTime {
    pub lo_ms: f64,
    pub hi_ms: f64,
}

impl MappedTime {
    #[allow(dead_code)] // consumed by the attribution engine
    pub fn overlaps(&self, other: &MappedTime) -> bool {
        self.lo_ms <= other.hi_ms && other.lo_ms <= self.hi_ms
    }
    #[allow(dead_code)] // consumed by the attribution engine
    pub fn half_width_ms(&self) -> f64 {
        (self.hi_ms - self.lo_ms).max(0.0) / 2.0
    }
}

/// One bracketed read of a source clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockSample {
    /// Host wall clock immediately before the read.
    pub host_before_ms: f64,
    /// Host wall clock immediately after the read.
    pub host_after_ms: f64,
    /// The source clock value read between the two host samples.
    pub source_ms: f64,
}

impl ClockSample {
    /// The host-minus-source offset this read allows.
    fn offset(&self) -> (f64, f64) {
        (
            self.host_before_ms - self.source_ms,
            self.host_after_ms - self.source_ms,
        )
    }
}

/// Precision floor: a half-width above this is not used to order events.
pub const PRECISION_FLOOR_MS: f64 = 50.0;
/// A sample older than this is not extrapolated.
pub const FRESHNESS_MS: f64 = 30_000.0;
/// Keep only this many recent samples per source.
pub const SAMPLES_PER_SOURCE: usize = 8;

#[derive(Default)]
pub struct ClockMap {
    /// CDP monotonic seconds, keyed by `(page, session)`.
    cdp: HashMap<(String, String), Vec<ClockSample>>,
    /// Page `performance.timeOrigin + performance.now()`, keyed by
    /// `(session, document)` so a session detach can drop them together.
    perf: HashMap<(String, String), Vec<ClockSample>>,
    /// Host time of the newest sample, for freshness.
    newest: HashMap<String, f64>,
    /// Incremented on every stored sample, so a mapping can name the exact
    /// clock evidence version it was computed from. A revision that relies on
    /// later samples can cite a newer version instead of looking identical to
    /// one derived from live state at decision time.
    version: u64,
}

impl ClockMap {
    pub fn new() -> Self {
        Self::default()
    }

    fn remember(samples: &mut Vec<ClockSample>, sample: ClockSample) {
        samples.push(sample);
        if samples.len() > SAMPLES_PER_SOURCE {
            samples.remove(0);
        }
    }

    /// Store a CDP sample and return the clock evidence version it established.
    pub fn add_cdp(
        &mut self,
        page: &str,
        session: &str,
        sample: ClockSample,
        host_now_ms: f64,
    ) -> u64 {
        let key = (page.to_string(), session.to_string());
        Self::remember(self.cdp.entry(key).or_default(), sample);
        self.newest
            .insert(format!("cdp:{page}:{session}"), host_now_ms);
        self.version += 1;
        self.version
    }

    /// Store a performance sample and return the clock evidence version it
    /// established.
    pub fn add_perf(
        &mut self,
        session: &str,
        document_id: &str,
        sample: ClockSample,
        host_now_ms: f64,
    ) -> u64 {
        let key = (session.to_string(), document_id.to_string());
        Self::remember(self.perf.entry(key).or_default(), sample);
        self.newest
            .insert(format!("perf:{session}:{document_id}"), host_now_ms);
        self.version += 1;
        self.version
    }

    /// The version of the clock evidence currently held. Mappings name it so a
    /// decision can be tied to the samples it was computed from.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Forget every mapping for a page/session, e.g. on detach or clear.
    pub fn forget_session(&mut self, page: &str, session: &str) {
        self.cdp.remove(&(page.to_string(), session.to_string()));
        self.newest.remove(&format!("cdp:{page}:{session}"));
        self.perf.retain(|(owner, _), _| owner != session);
        self.newest
            .retain(|key, _| !key.starts_with(&format!("perf:{session}:")));
    }

    /// Number of live CDP and performance sources, for capacity reporting.
    pub fn sources(&self) -> usize {
        self.cdp.len() + self.perf.len()
    }

    fn interval(
        samples: Option<&Vec<ClockSample>>,
        newest: Option<&f64>,
        host_now_ms: f64,
    ) -> Result<(f64, f64), ClockStatus> {
        let Some(samples) = samples.filter(|s| !s.is_empty()) else {
            return Err(ClockStatus::Missing);
        };
        if newest.is_some_and(|newest| host_now_ms - newest > FRESHNESS_MS) {
            return Err(ClockStatus::Stale);
        }
        // Intersect the per-sample offset brackets. A non-empty intersection
        // means every read agrees on a bounded offset.
        let mut lo = f64::NEG_INFINITY;
        let mut hi = f64::INFINITY;
        for sample in samples {
            let (sample_lo, sample_hi) = sample.offset();
            lo = lo.max(sample_lo);
            hi = hi.min(sample_hi);
        }
        if lo > hi {
            return Err(ClockStatus::Conflict);
        }
        if (hi - lo) / 2.0 > PRECISION_FLOOR_MS {
            return Err(ClockStatus::Uncertain);
        }
        Ok((lo, hi))
    }

    #[allow(dead_code)] // consumed by the attribution engine
    pub fn map_cdp(
        &self,
        page: &str,
        session: &str,
        seconds: f64,
        host_now_ms: f64,
    ) -> Result<MappedTime, ClockStatus> {
        self.map_cdp_version(page, session, seconds, host_now_ms)
            .map(|(mapped, _)| mapped)
    }

    /// Same as [`map_cdp`], also returning the clock evidence version the
    /// interval was computed from.
    pub fn map_cdp_version(
        &self,
        page: &str,
        session: &str,
        seconds: f64,
        host_now_ms: f64,
    ) -> Result<(MappedTime, u64), ClockStatus> {
        let key = (page.to_string(), session.to_string());
        let (lo, hi) = Self::interval(
            self.cdp.get(&key),
            self.newest.get(&format!("cdp:{page}:{session}")),
            host_now_ms,
        )?;
        let source_ms = seconds * 1000.0;
        Ok((
            MappedTime {
                lo_ms: source_ms + lo,
                hi_ms: source_ms + hi,
            },
            self.version,
        ))
    }

    /// Build the clock evidence for one CDP source time. A failed mapping keeps
    /// the source value, status, version and sample ref instead of collapsing
    /// to a point.
    pub fn evidence_cdp(
        &self,
        page: &str,
        session: &str,
        seconds: f64,
        host_now_ms: f64,
    ) -> ClockEvidence {
        let source_ms = seconds * 1000.0;
        match self.map_cdp_version(page, session, seconds, host_now_ms) {
            Ok((interval, version)) => ClockEvidence {
                source: ClockSource::Cdp,
                source_identity: format!("cdp:{page}:{session}"),
                source_ms,
                status: ClockStatus::Mapped,
                version,
                sample_ref: sample_ref(version),
                interval: Some(interval),
            },
            Err(status) => ClockEvidence {
                source: ClockSource::Cdp,
                source_identity: format!("cdp:{page}:{session}"),
                source_ms,
                status,
                version: self.version,
                sample_ref: sample_ref(self.version),
                interval: None,
            },
        }
    }

    /// Build the clock evidence for one page performance source time.
    pub fn evidence_perf(
        &self,
        session: &str,
        document_id: &str,
        clock_ms: f64,
        host_now_ms: f64,
    ) -> ClockEvidence {
        match self.map_perf_version(session, document_id, clock_ms, host_now_ms) {
            Ok((interval, version)) => ClockEvidence {
                source: ClockSource::Performance,
                source_identity: format!("perf:{session}:{document_id}"),
                source_ms: clock_ms,
                status: ClockStatus::Mapped,
                version,
                sample_ref: sample_ref(version),
                interval: Some(interval),
            },
            Err(status) => ClockEvidence {
                source: ClockSource::Performance,
                source_identity: format!("perf:{session}:{document_id}"),
                source_ms: clock_ms,
                status,
                version: self.version,
                sample_ref: sample_ref(self.version),
                interval: None,
            },
        }
    }

    /// Map a page performance clock value (timeOrigin + performance.now()).
    #[allow(dead_code)] // consumed by the attribution engine
    pub fn map_perf(
        &self,
        session: &str,
        document_id: &str,
        clock_ms: f64,
        host_now_ms: f64,
    ) -> Result<MappedTime, ClockStatus> {
        self.map_perf_version(session, document_id, clock_ms, host_now_ms)
            .map(|(mapped, _)| mapped)
    }

    /// Same as [`map_perf`], also returning the clock evidence version the
    /// interval was computed from.
    pub fn map_perf_version(
        &self,
        session: &str,
        document_id: &str,
        clock_ms: f64,
        host_now_ms: f64,
    ) -> Result<(MappedTime, u64), ClockStatus> {
        let key = (session.to_string(), document_id.to_string());
        let (lo, hi) = Self::interval(
            self.perf.get(&key),
            self.newest.get(&format!("perf:{session}:{document_id}")),
            host_now_ms,
        )?;
        Ok((
            MappedTime {
                lo_ms: clock_ms + lo,
                hi_ms: clock_ms + hi,
            },
            self.version,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(before: f64, after: f64, source: f64) -> ClockSample {
        ClockSample {
            host_before_ms: before,
            host_after_ms: after,
            source_ms: source,
        }
    }

    #[test]
    fn a_missing_source_never_maps() {
        let map = ClockMap::new();
        assert_eq!(
            map.map_cdp("p", "", 1.0, 1_000.0),
            Err(ClockStatus::Missing)
        );
        assert_eq!(
            map.map_perf("", "d", 10.0, 1_000.0),
            Err(ClockStatus::Missing)
        );
    }

    #[test]
    fn a_bracketed_sample_maps_within_its_interval() {
        let mut map = ClockMap::new();
        // Read between host 1000 and 1004, source 500 → offset 500..504.
        map.add_cdp("p", "", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        let mapped = map.map_cdp("p", "", 1.5, 1_002.0).unwrap();
        assert_eq!(mapped.lo_ms, 1_500.0 + 500.0);
        assert_eq!(mapped.hi_ms, 1_500.0 + 504.0);
        assert!(mapped.half_width_ms() <= PRECISION_FLOOR_MS);
    }

    #[test]
    fn a_mapping_names_the_clock_version_it_used() {
        let mut map = ClockMap::new();
        assert_eq!(map.version(), 0);
        map.add_perf("", "d", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        let (_, version) = map.map_perf_version("", "d", 510.0, 1_002.0).unwrap();
        assert_eq!(version, 1);
        map.add_perf("", "d", sample(1_010.0, 1_014.0, 510.0), 1_010.0);
        let (_, version) = map.map_perf_version("", "d", 510.0, 1_012.0).unwrap();
        assert_eq!(version, 2);
    }

    #[test]
    fn disagreeing_samples_conflict() {
        let mut map = ClockMap::new();
        map.add_cdp("p", "", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        // A later sample that would need a negative interval: offset -196..-192.
        map.add_cdp("p", "", sample(1_800.0, 1_804.0, 2_000.0), 1_800.0);
        assert_eq!(
            map.map_cdp("p", "", 1.5, 1_802.0),
            Err(ClockStatus::Conflict)
        );
    }

    #[test]
    fn a_wide_interval_is_uncertain() {
        let mut map = ClockMap::new();
        // 200 ms bracket → 100 ms half-width, above the floor.
        map.add_cdp("p", "", sample(1_000.0, 1_200.0, 500.0), 1_000.0);
        assert_eq!(
            map.map_cdp("p", "", 1.5, 1_100.0),
            Err(ClockStatus::Uncertain)
        );
    }

    #[test]
    fn a_stale_sample_is_not_extrapolated() {
        let mut map = ClockMap::new();
        map.add_perf("", "d", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        assert!(map.map_perf("", "d", 510.0, 1_010.0).is_ok());
        assert_eq!(
            map.map_perf("", "d", 510.0, 1_000.0 + FRESHNESS_MS + 1.0),
            Err(ClockStatus::Stale)
        );
    }

    #[test]
    fn forgetting_a_session_drops_its_mapping() {
        let mut map = ClockMap::new();
        map.add_cdp("p", "s", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        assert!(map.map_cdp("p", "s", 1.0, 1_000.0).is_ok());
        map.forget_session("p", "s");
        assert_eq!(
            map.map_cdp("p", "s", 1.0, 1_000.0),
            Err(ClockStatus::Missing)
        );
    }

    #[test]
    fn evidence_keeps_the_source_value_status_version_and_sample() {
        let mut map = ClockMap::new();
        assert_eq!(
            map.add_cdp("p", "s", sample(1_000.0, 1_004.0, 500.0), 1_000.0),
            1
        );
        let evidence = map.evidence_cdp("p", "s", 1.5, 1_002.0);
        assert_eq!(evidence.status, ClockStatus::Mapped);
        assert_eq!(evidence.version, 1);
        assert_eq!(evidence.sample_ref.as_deref(), Some("clock-1"));
        assert_eq!(evidence.source_ms, 1_500.0);
        assert_eq!(evidence.source_identity, "cdp:p:s");
        assert!(evidence.interval.is_some());
    }

    #[test]
    fn a_failed_mapping_keeps_its_source_value_and_version() {
        let mut map = ClockMap::new();
        map.add_perf("s", "d", sample(1_000.0, 1_004.0, 500.0), 1_000.0);
        // No sample for this document, so the mapping fails but the version of
        // the clock map at decision time is still named.
        let evidence = map.evidence_perf("s", "other", 510.0, 1_002.0);
        assert_eq!(evidence.status, ClockStatus::Missing);
        assert_eq!(evidence.version, 1);
        assert_eq!(evidence.sample_ref.as_deref(), Some("clock-1"));
        assert_eq!(evidence.source_ms, 510.0);
        assert!(evidence.interval.is_none());
    }

    #[test]
    fn overlapping_intervals_are_detected_not_resolved() {
        let a = MappedTime {
            lo_ms: 100.0,
            hi_ms: 110.0,
        };
        let b = MappedTime {
            lo_ms: 105.0,
            hi_ms: 115.0,
        };
        let c = MappedTime {
            lo_ms: 111.0,
            hi_ms: 120.0,
        };
        assert!(a.overlaps(&b));
        assert!(!a.overlaps(&c));
    }
}
