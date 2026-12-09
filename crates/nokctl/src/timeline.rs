//! `nokctl boot-timeline`: the boot stages of a node as a table.

use nok_api::v1::GetBootTimelineResponse;

/// Stages before the kernel; their time is in the detail.
const BEFORE_KERNEL: &[&str] = &["firmware"];

/// The lines to print: a header, one line per stage, and when the node booted.
/// Text from the node is escaped when printed, not here.
pub fn lines(timeline: &GetBootTimelineResponse) -> Vec<String> {
    let rows: Vec<[String; 4]> = rows(timeline);
    let width = |column: usize| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths = [width(0), width(1), width(2)];
    let mut lines: Vec<String> = rows
        .iter()
        .map(|[stage, at, delta, detail]| {
            let line = format!(
                "{stage:<w0$}  {at:>w1$}  {delta:>w2$}  {detail}",
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2],
            );
            line.trim_end().to_owned()
        })
        .collect();
    lines.push(footer(timeline));
    lines
}

fn rows(timeline: &GetBootTimelineResponse) -> Vec<[String; 4]> {
    let mut rows = vec![[
        "STAGE".to_owned(),
        "AT".to_owned(),
        "+DELTA".to_owned(),
        "DETAIL".to_owned(),
    ]];
    let mut previous: Option<u64> = None;
    for stage in &timeline.stages {
        let (at, delta) = if BEFORE_KERNEL.contains(&stage.name.as_str()) {
            ("-".to_owned(), String::new())
        } else {
            let at = stage.since_boot_ns;
            let delta = previous
                .map(|before| format!("+{}", seconds(at.saturating_sub(before))))
                .unwrap_or_default();
            previous = Some(at);
            (seconds(at), delta)
        };
        rows.push([stage.name.clone(), at, delta, stage.detail.clone()]);
    }
    rows
}

fn seconds(nanos: u64) -> String {
    format!("{:.3} s", nanos as f64 / 1e9)
}

fn footer(timeline: &GetBootTimelineResponse) -> String {
    let id = match timeline.boot_id.as_str() {
        "" => "unknown".to_owned(),
        id => id.to_owned(),
    };
    if timeline.clock_synchronized {
        format!(
            "booted {} by the node clock, boot id {id}",
            utc(timeline.boot_unix_ns)
        )
    } else {
        format!("boot time unknown: the node clock is not synchronized, boot id {id}")
    }
}

/// `YYYY-MM-DD hh:mm:ss UTC`.
fn utc(unix_ns: i64) -> String {
    let seconds = unix_ns.div_euclid(1_000_000_000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// Year, month and day of a day count since 1970-01-01 (proleptic Gregorian
/// calendar; Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use nok_api::v1::BootStage;

    use super::*;

    fn stage(name: &str, since_boot_ns: u64, detail: &str) -> BootStage {
        BootStage {
            name: name.into(),
            since_boot_ns,
            detail: detail.into(),
        }
    }

    #[test]
    fn stages_are_a_table_with_deltas() {
        let timeline = GetBootTimelineResponse {
            boot_id: "3f2a".into(),
            stages: vec![
                stage(
                    "firmware",
                    0,
                    "2.250 s from reset to the kernel (ACPI FPDT)",
                ),
                stage("kernel", 0, ""),
                stage("init.start", 412_000_000, ""),
                stage("state.done", 880_000_000, "disk"),
                stage("network.up", 1_950_000_000, "eth0 10.0.2.15/24"),
            ],
            clock_synchronized: true,
            boot_unix_ns: 1_796_810_401_000_000_000,
        };
        assert_eq!(
            lines(&timeline),
            [
                "STAGE            AT    +DELTA  DETAIL",
                "firmware          -            2.250 s from reset to the kernel (ACPI FPDT)",
                "kernel      0.000 s",
                "init.start  0.412 s  +0.412 s",
                "state.done  0.880 s  +0.468 s  disk",
                "network.up  1.950 s  +1.070 s  eth0 10.0.2.15/24",
                "booted 2026-12-09 10:00:01 UTC by the node clock, boot id 3f2a",
            ]
        );
    }

    #[test]
    fn an_unsynchronized_clock_gives_no_boot_time() {
        let timeline = GetBootTimelineResponse {
            stages: vec![stage("kernel", 0, "")],
            boot_unix_ns: 5,
            ..Default::default()
        };
        assert_eq!(
            lines(&timeline).last().unwrap(),
            "boot time unknown: the node clock is not synchronized, boot id unknown"
        );
    }

    #[test]
    fn dates_are_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400_000_000_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(-1_000_000_000), "1969-12-31 23:59:59 UTC");
        assert_eq!(utc(4_102_444_799_999_999_999), "2099-12-31 23:59:59 UTC");
    }
}
