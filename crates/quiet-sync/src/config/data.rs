use serde::Deserialize;

use super::{ConfigError, DAY_MS, HOUR_MS, duration, positive};

const GIB: i64 = 1 << 30;

#[derive(Debug)]
pub struct Limits {
    pub max_file_size: i64,
    pub max_files_per_library: Option<i64>,
    pub max_upload_per_hour: Option<i64>,
}

#[derive(Debug)]
pub struct Data {
    /// None means unlimited. Zero prevents new bytes from being stored.
    pub default_quota: Option<i64>,
    pub history: History,
    pub trash_days: i64,
    pub upload_protection_hours: i64,
    pub gc_interval_hours: i64,
    pub max_export_size: i64,
    pub export_ttl_hours: i64,
    pub allow_account_deletion: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum History {
    Forever,
    Tiered {
        full_days: i64,
        hourly_until_days: i64,
        daily_until_days: i64,
        weekly_until_days: i64,
    },
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLimits {
    max_file_size: Option<String>,
    max_files_per_library: Option<i64>,
    max_upload_per_hour: Option<String>,
}

impl RawLimits {
    pub(super) fn validate(self) -> Result<Limits, ConfigError> {
        let max_file_size = size(
            self.max_file_size.as_deref().unwrap_or("1GiB"),
            "limits.max_file_size",
        )?;
        if max_file_size > GIB {
            return Err(ConfigError::field(
                "limits.max_file_size",
                "must not exceed 1 GiB",
            ));
        }
        Ok(Limits {
            max_file_size,
            max_files_per_library: self
                .max_files_per_library
                .map(|n| positive(n, "limits.max_files_per_library"))
                .transpose()?,
            max_upload_per_hour: self
                .max_upload_per_hour
                .map(|s| size(&s, "limits.max_upload_per_hour"))
                .transpose()?,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawData {
    default_quota: Option<String>,
    #[serde(default)]
    history: RawHistory,
    trash_days: Option<i64>,
    upload_protection_hours: Option<i64>,
    gc_interval_hours: Option<i64>,
    max_export_size: Option<String>,
    export_ttl_hours: Option<i64>,
    allow_account_deletion: Option<bool>,
}

impl RawData {
    pub(super) fn validate(self) -> Result<Data, ConfigError> {
        Ok(Data {
            default_quota: self
                .default_quota
                .map(|s| bytes(&s, "data.default_quota"))
                .transpose()?,
            history: self.history.validate()?,
            trash_days: duration(self.trash_days.unwrap_or(30), DAY_MS, "data.trash_days")?,
            upload_protection_hours: duration(
                self.upload_protection_hours.unwrap_or(24),
                HOUR_MS,
                "data.upload_protection_hours",
            )?,
            gc_interval_hours: duration(
                self.gc_interval_hours.unwrap_or(6),
                HOUR_MS,
                "data.gc_interval_hours",
            )?,
            max_export_size: size(
                self.max_export_size.as_deref().unwrap_or("10GiB"),
                "data.max_export_size",
            )?,
            export_ttl_hours: duration(
                self.export_ttl_hours.unwrap_or(24),
                HOUR_MS,
                "data.export_ttl_hours",
            )?,
            allow_account_deletion: self.allow_account_deletion.unwrap_or(true),
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHistory {
    mode: Option<String>,
    full_days: Option<i64>,
    hourly_until_days: Option<i64>,
    daily_until_days: Option<i64>,
    weekly_until_days: Option<i64>,
}

impl RawHistory {
    fn validate(self) -> Result<History, ConfigError> {
        let tiers = [
            (self.full_days, 7, "data.history.full_days"),
            (self.hourly_until_days, 30, "data.history.hourly_until_days"),
            (self.daily_until_days, 180, "data.history.daily_until_days"),
            (
                self.weekly_until_days,
                365,
                "data.history.weekly_until_days",
            ),
        ];
        match self.mode.as_deref().unwrap_or("forever") {
            "forever" => {
                for (value, _, path) in tiers {
                    if value.is_some() {
                        return Err(ConfigError::field(path, "requires tiered history"));
                    }
                }
                return Ok(History::Forever);
            }
            "tiered" => {}
            _ => {
                return Err(ConfigError::field(
                    "data.history.mode",
                    "expected forever or tiered",
                ));
            }
        }

        let mut previous = 0;
        for (value, default, path) in tiers {
            let days = duration(value.unwrap_or(default), DAY_MS, path)?;
            if days <= previous {
                return Err(ConfigError::field(
                    path,
                    "history thresholds must increase strictly",
                ));
            }
            previous = days;
        }
        let [
            full_days,
            hourly_until_days,
            daily_until_days,
            weekly_until_days,
        ] = tiers.map(|(value, default, _)| value.unwrap_or(default));
        Ok(History::Tiered {
            full_days,
            hourly_until_days,
            daily_until_days,
            weekly_until_days,
        })
    }
}

fn size(text: &str, path: &str) -> Result<i64, ConfigError> {
    positive(bytes(text, path)?, path)
}

pub(crate) fn bytes(text: &str, path: &str) -> Result<i64, ConfigError> {
    let invalid = || {
        ConfigError::field(
            path,
            "expected an unsigned integer and a unit such as MB or MiB",
        )
    };
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(invalid)?;
    let (number, unit) = text.split_at(split);
    let multiplier = match unit {
        "B" => 1,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => GIB,
        "TiB" => 1 << 40,
        _ => return Err(invalid()),
    };
    if number.is_empty() {
        return Err(invalid());
    }
    number
        .parse::<i64>()
        .ok()
        .and_then(|amount| amount.checked_mul(multiplier))
        .ok_or_else(|| ConfigError::field(path, "byte count exceeds the signed 64-bit range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_zero_quota_are_distinct() {
        let limits = RawLimits::default().validate().unwrap();
        assert_eq!(limits.max_file_size, GIB);
        assert_eq!(limits.max_files_per_library, None);
        assert_eq!(limits.max_upload_per_hour, None);

        let data = RawData::default().validate().unwrap();
        assert_eq!(data.default_quota, None);
        assert_eq!(data.history, History::Forever);
        assert_eq!(data.trash_days, 30);
        assert_eq!(data.upload_protection_hours, 24);
        assert_eq!(data.gc_interval_hours, 6);
        assert_eq!(data.max_export_size, 10 * GIB);
        assert_eq!(data.export_ttl_hours, 24);
        assert!(data.allow_account_deletion);

        let raw: RawData = toml::from_str("default_quota = '0B'").unwrap();
        assert_eq!(raw.validate().unwrap().default_quota, Some(0));
    }

    #[test]
    fn limits_use_exact_byte_counts() {
        let raw: RawLimits =
            toml::from_str("max_file_size = '1024MiB'\nmax_upload_per_hour = '500MB'").unwrap();
        let limits = raw.validate().unwrap();
        assert_eq!(limits.max_file_size, GIB);
        assert_eq!(limits.max_upload_per_hour, Some(500_000_000));
        for input in [
            "max_file_size = '1073741825B'",
            "max_file_size = '0B'",
            "max_files_per_library = -1",
            "max_upload_per_hour = '0GB'",
        ] {
            let raw: RawLimits = toml::from_str(input).unwrap();
            assert!(raw.validate().is_err());
        }
    }

    #[test]
    fn capacities_require_whole_numbers_and_case_sensitive_units() {
        let parse = |s| bytes(s, "data.default_quota");
        assert_eq!(parse("10GB").unwrap(), 10_000_000_000);
        assert_eq!(parse("9223372036854775807B").unwrap(), i64::MAX);
        for s in [
            "",
            "B",
            "1",
            "-1GB",
            "+1B",
            "1.5MB",
            "1 GB",
            "1kb",
            "8388608TiB",
            "9223372036854775808B",
        ] {
            assert!(parse(s).is_err());
        }
    }

    #[test]
    fn tiered_history_fills_missing_bounds_before_checking_order() {
        let raw: RawData =
            toml::from_str("[history]\nmode = 'tiered'\nhourly_until_days = 60").unwrap();
        assert_eq!(
            raw.validate().unwrap().history,
            History::Tiered {
                full_days: 7,
                hourly_until_days: 60,
                daily_until_days: 180,
                weekly_until_days: 365,
            }
        );
    }

    #[test]
    fn invalid_history_and_lifecycle_values_fail_validation() {
        for input in [
            "[history]\nmode = 'weekly'",
            "[history]\nfull_days = 7",
            "[history]\nmode = 'tiered'\nfull_days = 30",
            "[history]\nmode = 'tiered'\ndaily_until_days = 400",
            "[history]\nmode = 'tiered'\nweekly_until_days = 106751991168",
            "trash_days = 0",
            "gc_interval_hours = 2562047788016",
            "max_export_size = '0B'",
        ] {
            let raw: RawData = toml::from_str(input).unwrap();
            assert!(raw.validate().is_err());
        }
    }
}
