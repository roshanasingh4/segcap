//! Aggregation of the Windows `\GPU Engine(*)\Utilization Percentage`
//! performance counter (platform-neutral so it is tested everywhere).
//!
//! The counter has one instance per (process, adapter, engine), named like
//! `pid_1234_luid_0x00000000_0x0000C3D1_phys_0_eng_5_engtype_VideoEncode`.
//! An engine's utilisation is the sum over processes; a figure for a kind
//! of engine is the maximum over the engines of that kind, on any adapter.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GpuUtilisation {
    /// The busiest engine of any type.
    pub busiest: Option<f64>,
    /// The busiest engine of type `3D`.
    pub three_d: Option<f64>,
    /// The busiest engine of type `VideoEncode`.
    pub video_encode: Option<f64>,
}

/// Split an instance name into (engine identity, engine type).
fn parse_instance(name: &str) -> Option<(&str, &str)> {
    let (head, engtype) = name.rsplit_once("_engtype_")?;
    let engine = &head[head.find("luid_")?..];
    Some((engine, engtype.trim()))
}

/// Combine per-instance values (percent) into per-kind figures. A kind for
/// which the system reports no engine stays `None`.
pub fn aggregate<'a>(instances: impl IntoIterator<Item = (&'a str, f64)>) -> GpuUtilisation {
    let mut engines: BTreeMap<(&str, &str), f64> = BTreeMap::new();
    for (name, value) in instances {
        if !value.is_finite() {
            continue;
        }
        if let Some(key) = parse_instance(name) {
            *engines.entry(key).or_insert(0.0) += value.max(0.0);
        }
    }
    let busiest_of = |want: Option<&str>| {
        engines
            .iter()
            .filter(|((_, t), _)| want.is_none_or(|w| t.eq_ignore_ascii_case(w)))
            .map(|(_, &v)| v.min(100.0))
            .reduce(f64::max)
    };
    GpuUtilisation {
        busiest: busiest_of(None),
        three_d: busiest_of(Some("3D")),
        video_encode: busiest_of(Some("VideoEncode")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "luid_0x00000000_0x0000C3D1_phys_0";

    #[test]
    fn parses_instance_names() {
        assert_eq!(
            parse_instance(&format!("pid_1234_{A}_eng_5_engtype_VideoEncode")),
            Some(("luid_0x00000000_0x0000C3D1_phys_0_eng_5", "VideoEncode"))
        );
        assert_eq!(parse_instance("_Total"), None);
        assert_eq!(parse_instance("pid_1_engtype_3D"), None);
    }

    #[test]
    fn sums_processes_per_engine_and_takes_the_busiest_engine() {
        let names = [
            (format!("pid_10_{A}_eng_0_engtype_3D"), 20.0),
            (format!("pid_11_{A}_eng_0_engtype_3D"), 15.0),
            (format!("pid_10_{A}_eng_1_engtype_3D"), 5.0),
            (format!("pid_10_{A}_eng_5_engtype_VideoEncode"), 42.5),
            (format!("pid_10_{A}_eng_4_engtype_VideoDecode"), 60.0),
            // A second adapter.
            (
                "pid_10_luid_0x00000000_0x00001111_phys_0_eng_0_engtype_3D".to_string(),
                1.0,
            ),
            ("garbage".to_string(), 99.0),
        ];
        let g = aggregate(names.iter().map(|(n, v)| (n.as_str(), *v)));
        assert_eq!(g.three_d, Some(35.0));
        assert_eq!(g.video_encode, Some(42.5));
        assert_eq!(g.busiest, Some(60.0));
    }

    #[test]
    fn caps_at_100_and_reports_missing_kinds_as_none() {
        let names = [
            (format!("pid_10_{A}_eng_0_engtype_3D"), 80.0),
            (format!("pid_11_{A}_eng_0_engtype_3D"), 70.0),
            (format!("pid_12_{A}_eng_0_engtype_3D"), f64::NAN),
        ];
        let g = aggregate(names.iter().map(|(n, v)| (n.as_str(), *v)));
        assert_eq!(g.three_d, Some(100.0));
        assert_eq!(g.busiest, Some(100.0));
        assert_eq!(g.video_encode, None);
        assert_eq!(aggregate(std::iter::empty()), GpuUtilisation::default());
    }
}
