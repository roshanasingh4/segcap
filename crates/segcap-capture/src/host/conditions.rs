//! Two facts about the machine that decide whether now is a good time to
//! upload: what the network connection costs, and whether the PC runs on
//! battery.
//!
//! Windows knows whether a connection is metered: the user marks a Wi-Fi
//! network as such, and mobile broadband and phone tethering are marked by
//! default. The connection cost API (`NetworkInformation`) reports it for
//! the connection that currently reaches the internet.
//!
//! Both readings can be "unknown" (no connection, a desktop without a
//! battery driver, another platform). Unknown never holds anything back.

/// The cost type Windows reports for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostType {
    Unknown,
    /// No usage charges or limits.
    Unrestricted,
    /// Use is unrestricted up to a limit.
    Fixed,
    /// Charged by use.
    Variable,
}

/// Whether uploading over the current connection costs the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetworkCost {
    /// Not known: no connection, or the system does not say.
    #[default]
    Unknown,
    Unrestricted,
    /// Metered: a data plan with a limit or a charge by use, roaming, or
    /// a plan whose limit is already used up.
    Metered,
}

/// Turns what Windows reports into the one question that matters here.
/// A plan that is roaming or over its limit is metered whatever its
/// type says.
pub fn classify_cost(kind: CostType, roaming: bool, over_limit: bool) -> NetworkCost {
    if roaming || over_limit {
        return NetworkCost::Metered;
    }
    match kind {
        CostType::Fixed | CostType::Variable => NetworkCost::Metered,
        CostType::Unrestricted => NetworkCost::Unrestricted,
        CostType::Unknown => NetworkCost::Unknown,
    }
}

/// The cost of the connection that reaches the internet right now.
pub fn network_cost() -> NetworkCost {
    imp::network_cost()
}

/// What the PC runs on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PowerSource {
    #[default]
    Unknown,
    Mains,
    Battery,
}

/// From `SYSTEM_POWER_STATUS::ACLineStatus`: 0 is offline (battery), 1 is
/// online, 255 is unknown.
pub fn classify_power(ac_line_status: u8) -> PowerSource {
    match ac_line_status {
        0 => PowerSource::Battery,
        1 => PowerSource::Mains,
        _ => PowerSource::Unknown,
    }
}

/// What the PC runs on right now.
pub fn power_source() -> PowerSource {
    imp::power_source()
}

#[cfg(windows)]
mod imp {
    use super::{classify_cost, classify_power, CostType, NetworkCost, PowerSource};
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    pub fn network_cost() -> NetworkCost {
        // No profile means no internet connection: nothing to say.
        let read = || -> windows::core::Result<NetworkCost> {
            let cost = NetworkInformation::GetInternetConnectionProfile()?.GetConnectionCost()?;
            let kind = match cost.NetworkCostType()? {
                NetworkCostType::Unrestricted => CostType::Unrestricted,
                NetworkCostType::Fixed => CostType::Fixed,
                NetworkCostType::Variable => CostType::Variable,
                _ => CostType::Unknown,
            };
            Ok(classify_cost(
                kind,
                cost.Roaming().unwrap_or(false),
                cost.OverDataLimit().unwrap_or(false),
            ))
        };
        read().unwrap_or(NetworkCost::Unknown)
    }

    pub fn power_source() -> PowerSource {
        let mut status = SYSTEM_POWER_STATUS::default();
        // SAFETY: `status` is a valid out structure.
        match unsafe { GetSystemPowerStatus(&mut status) } {
            Ok(()) => classify_power(status.ACLineStatus),
            Err(_) => PowerSource::Unknown,
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{NetworkCost, PowerSource};

    pub fn network_cost() -> NetworkCost {
        NetworkCost::Unknown
    }

    pub fn power_source() -> PowerSource {
        PowerSource::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_with_a_limit_or_a_charge_is_metered() {
        assert_eq!(
            classify_cost(CostType::Unrestricted, false, false),
            NetworkCost::Unrestricted
        );
        assert_eq!(
            classify_cost(CostType::Fixed, false, false),
            NetworkCost::Metered
        );
        assert_eq!(
            classify_cost(CostType::Variable, false, false),
            NetworkCost::Metered
        );
        assert_eq!(
            classify_cost(CostType::Unknown, false, false),
            NetworkCost::Unknown
        );
    }

    #[test]
    fn roaming_and_a_used_up_plan_are_metered_whatever_the_type() {
        for kind in [CostType::Unknown, CostType::Unrestricted, CostType::Fixed] {
            assert_eq!(classify_cost(kind, true, false), NetworkCost::Metered);
            assert_eq!(classify_cost(kind, false, true), NetworkCost::Metered);
        }
    }

    #[test]
    fn the_ac_line_says_what_the_pc_runs_on() {
        assert_eq!(classify_power(0), PowerSource::Battery);
        assert_eq!(classify_power(1), PowerSource::Mains);
        assert_eq!(classify_power(255), PowerSource::Unknown);
        assert_eq!(classify_power(7), PowerSource::Unknown);
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_do_not_know() {
        assert_eq!(network_cost(), NetworkCost::Unknown);
        assert_eq!(power_source(), PowerSource::Unknown);
    }
}
