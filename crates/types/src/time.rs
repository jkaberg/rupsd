//! `BootTime`. No clock is read here.
use core::time::Duration;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Time since boot (`CLOCK_BOOTTIME`) as a duration; checked arithmetic only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BootTime(pub Duration);

impl BootTime {
    /// `self + d`, or `None` on overflow.
    pub fn checked_add(self, d: Duration) -> Option<BootTime> {
        self.0.checked_add(d).map(BootTime)
    }
    /// `self - d`, or `None` if it would go below zero.
    pub fn checked_sub(self, d: Duration) -> Option<BootTime> {
        self.0.checked_sub(d).map(BootTime)
    }
    /// `self - earlier`, zero if `earlier` is later.
    pub fn saturating_duration_since(self, earlier: BootTime) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

/// Wire form: float seconds (`183420.5`).
impl Serialize for BootTime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(self.0.as_secs_f64())
    }
}

impl<'de> Deserialize<'de> for BootTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let secs = f64::deserialize(d)?;
        if !secs.is_finite() || secs < 0.0 {
            return Err(serde::de::Error::custom(
                "boot time must be a finite, non-negative number of seconds",
            ));
        }
        Duration::try_from_secs_f64(secs)
            .map(BootTime)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_float_seconds() {
        // Example: "on_battery_since":183420.5
        let t = BootTime(Duration::from_millis(183_420_500));
        assert_eq!(serde_json::to_string(&t).unwrap(), "183420.5");
        assert_eq!(serde_json::from_str::<BootTime>("183420.5").unwrap(), t);
        assert_eq!(
            serde_json::from_str::<BootTime>("183431").unwrap(),
            BootTime(Duration::from_secs(183_431))
        );
    }

    #[test]
    fn rejects_bad_seconds() {
        for bad in [
            "-1.0",
            "-0.5",
            "1e999",
            "\"x\"",
            "null",
            "{\"secs\":1,\"nanos\":0}",
        ] {
            assert!(serde_json::from_str::<BootTime>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn arithmetic_and_order() {
        let a = BootTime(Duration::from_secs(5));
        let b = BootTime(Duration::from_secs(8));
        assert!(a < b);
        assert_eq!(a.checked_add(Duration::from_secs(3)), Some(b));
        assert_eq!(b.checked_sub(Duration::from_secs(3)), Some(a));
        assert_eq!(a.checked_sub(Duration::from_secs(6)), None);
        assert_eq!(
            BootTime(Duration::MAX).checked_add(Duration::from_nanos(1)),
            None
        );
        assert_eq!(b.saturating_duration_since(a), Duration::from_secs(3));
        assert_eq!(a.saturating_duration_since(b), Duration::ZERO);
    }
}
